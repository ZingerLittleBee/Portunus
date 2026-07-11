//! 016-deployment-roster-foundations — the `RuleDeployment` command
//! surface (contracts/rule-deployment.md).
//!
//! This module is becoming the only code allowed to mutate rule lifecycle
//! state or produce rule runtime effects. This slice lands the retirement
//! core (`retire`); `deploy` / `reconcile` / `apply_status` /
//! `ingest_stats` migrate here in the US2 phase of the same feature.

pub mod retire;

pub use retire::{CommittedRetirementBatch, RetireCause, RetirementEntry};
