//! In-process gRPC test control client (016 / FR-001, research.md R-007).
//!
//! A real protocol peer — tonic channel over loopback TLS with the server
//! certificate pinned by SHA-256, bearer token in metadata, speaking the
//! production `portunus.proto` — NOT a mock. It exists so characterization
//! tests can craft `RuleStatus` frames with arbitrary `request_id`s,
//! delay/reorder delivery, and close the control stream at a chosen moment
//! (the deterministic "send provably failed" construction).

use std::sync::Arc;
use std::time::Duration;

use portunus_proto::v1::{
    ActivationOutcome, ClientMessage, CredentialBundle, EnrollClientRequest, Hello, Protocol,
    RuleStats, RuleStatus, ServerMessage, StatsReport,
    client_enrollment_client::ClientEnrollmentClient, client_message,
    control_client::ControlClient, server_message,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Request;
use tonic::metadata::MetadataValue;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};

/// Mirrors `portunus-client`'s fingerprint-pinned verifier (that crate is
/// bin-only, so the ~60 lines are replicated for the test peer).
#[derive(Debug)]
struct PinnedCertVerifier {
    expected_sha256: String,
    provider: Arc<CryptoProvider>,
}

impl PinnedCertVerifier {
    fn new(pin: &str) -> Self {
        assert!(
            portunus_core::fingerprint::is_valid_sha256_hex(pin),
            "bad pin: {pin}"
        );
        let provider = CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
        Self {
            expected_sha256: pin.to_ascii_lowercase(),
            provider,
        }
    }
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = portunus_core::fingerprint::sha256_hex(end_entity.as_ref());
        if got.eq_ignore_ascii_case(&self.expected_sha256) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("test pin mismatch".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn pinned_endpoint(endpoint: &str, pin: &str) -> Endpoint {
    let verifier = Arc::new(PinnedCertVerifier::new(pin));
    Endpoint::from_shared(format!("https://{endpoint}"))
        .expect("endpoint uri")
        .tls_config_with_verifier(ClientTlsConfig::new(), verifier)
        .expect("tls config")
}

/// Parsed `portunus://host:port/enroll?pin=sha256:<hex>&code=<code>` URI.
pub struct EnrollmentUri {
    pub endpoint: String,
    pub pin_sha256: String,
    pub code: String,
}

pub fn parse_enrollment_uri(raw: &str) -> EnrollmentUri {
    let rest = raw
        .strip_prefix("portunus://")
        .unwrap_or_else(|| panic!("not a portunus URI: {raw}"));
    let (endpoint, query) = rest.split_once('?').map_or_else(
        || panic!("no query in URI: {raw}"),
        |(head, q)| (head.trim_end_matches("/enroll"), q),
    );
    let endpoint = endpoint.trim_end_matches('/').to_string();
    let mut pin = None;
    let mut code = None;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "pin" => pin = Some(v.trim_start_matches("sha256:").to_string()),
            "code" => code = Some(v.to_string()),
            _ => {}
        }
    }
    EnrollmentUri {
        endpoint,
        pin_sha256: pin.expect("pin in URI"),
        code: code.expect("code in URI"),
    }
}

/// Redeem an enrollment URI over the real gRPC `ClientEnrollment/Enroll`.
/// The URI's own endpoint is ignored in favor of `grpc_addr` because the
/// advertised endpoint may differ from the ephemeral loopback port.
pub async fn enroll(grpc_addr: &str, uri: &str) -> CredentialBundle {
    try_enroll(grpc_addr, uri).await.expect("enroll rpc")
}

/// Fallible redeem — used to pin consumed/expired-code rejection.
pub async fn try_enroll(grpc_addr: &str, uri: &str) -> Result<CredentialBundle, tonic::Status> {
    let parsed = parse_enrollment_uri(uri);
    let channel = pinned_endpoint(grpc_addr, &parsed.pin_sha256)
        .connect()
        .await
        .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
    Ok(ClientEnrollmentClient::new(channel)
        .enroll(Request::new(EnrollClientRequest { code: parsed.code }))
        .await?
        .into_inner())
}

/// A connected control-stream session. All methods are async; tests hold a
/// multi-thread runtime via `#[tokio::test(flavor = "multi_thread")]` or
/// drive it with a local runtime.
pub struct TestControlClient {
    outbound: Option<mpsc::Sender<ClientMessage>>,
    inbound: tonic::Streaming<ServerMessage>,
}

impl TestControlClient {
    /// Fallible connect: surfaces the gRPC status (e.g. UNAUTHENTICATED for
    /// a revoked bearer) instead of panicking.
    pub async fn try_connect(
        grpc_addr: &str,
        pin: &str,
        token: &str,
    ) -> Result<Self, tonic::Status> {
        let channel: Channel = pinned_endpoint(grpc_addr, pin)
            .connect()
            .await
            .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
        let value: MetadataValue<_> = format!("Bearer {token}").parse().expect("bearer metadata");
        let mut grpc = ControlClient::with_interceptor(channel, move |mut req: Request<()>| {
            req.metadata_mut().insert("authorization", value.clone());
            Ok(req)
        });
        let (tx, rx) = mpsc::channel::<ClientMessage>(64);
        tx.send(ClientMessage {
            payload: Some(client_message::Payload::Hello(Hello {
                protocol_version: "1.0.0".to_string(),
                client_version: env!("CARGO_PKG_VERSION").to_string(),
                supported_protocols: vec![Protocol::Tcp as i32, Protocol::Udp as i32],
            })),
        })
        .await
        .expect("queue hello");
        let mut inbound = grpc
            .channel(Request::new(ReceiverStream::new(rx)))
            .await?
            .into_inner();
        // Auth failures may also surface as a stream error before Welcome.
        let first = tokio::time::timeout(Duration::from_secs(10), inbound.message())
            .await
            .map_err(|_| tonic::Status::deadline_exceeded("no Welcome"))??
            .ok_or_else(|| tonic::Status::aborted("stream closed before Welcome"))?;
        assert!(
            matches!(first.payload, Some(server_message::Payload::Welcome(_))),
            "first frame must be Welcome, got {first:?}"
        );
        Ok(Self {
            outbound: Some(tx),
            inbound,
        })
    }

    /// Loop-drain frames until the server ends the stream (`true`) or the
    /// deadline passes with the stream still open (`false`).
    pub async fn stream_ended(&mut self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            match tokio::time::timeout(remaining, self.inbound.message()).await {
                Ok(Ok(Some(_frame))) => {}
                Ok(Ok(None) | Err(_)) => return true,
                Err(_elapsed) => return false,
            }
        }
    }

    /// Open the bidi Channel with pinned TLS + bearer token and send Hello.
    /// Waits for (and swallows) the Welcome frame.
    pub async fn connect(grpc_addr: &str, pin: &str, token: &str) -> Self {
        Self::try_connect(grpc_addr, pin, token)
            .await
            .expect("connect control channel")
    }

    /// Next server frame within `timeout`, or `None` on timeout/stream end.
    pub async fn recv(&mut self, timeout: Duration) -> Option<server_message::Payload> {
        let msg = tokio::time::timeout(timeout, self.inbound.message())
            .await
            .ok()?
            .ok()??;
        msg.payload
    }

    /// Next `RuleUpdate`, skipping unrelated frames (quota pushes etc.).
    pub async fn next_rule_update(
        &mut self,
        timeout: Duration,
    ) -> Option<portunus_proto::v1::RuleUpdate> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            if let server_message::Payload::RuleUpdate(u) = self.recv(remaining).await? {
                return Some(u);
            }
        }
    }

    /// Send a crafted `RuleStatus` (any `request_id` — stale-attempt
    /// injection is the point).
    pub async fn send_status(
        &mut self,
        request_id: &str,
        rule_id: u64,
        outcome: ActivationOutcome,
        reason: &str,
    ) {
        self.send(client_message::Payload::RuleStatus(RuleStatus {
            request_id: request_id.to_string(),
            rule_id,
            outcome: outcome as i32,
            reason: reason.to_string(),
        }))
        .await;
    }

    /// Send a minimal `StatsReport` for one rule.
    pub async fn send_stats(&mut self, rule_id: u64, bytes_in: u64, bytes_out: u64) {
        self.send(client_message::Payload::StatsReport(StatsReport {
            stats: vec![RuleStats {
                rule_id,
                bytes_in,
                bytes_out,
                ..Default::default()
            }],
            ..Default::default()
        }))
        .await;
    }

    async fn send(&mut self, payload: client_message::Payload) {
        self.outbound
            .as_ref()
            .expect("stream open")
            .send(ClientMessage {
                payload: Some(payload),
            })
            .await
            .expect("send client message");
    }

    /// Half-close the outbound stream (the server observes the session end
    /// once the transport tears down). Receiving may still drain.
    pub fn close_outbound(&mut self) {
        self.outbound.take();
    }
}
