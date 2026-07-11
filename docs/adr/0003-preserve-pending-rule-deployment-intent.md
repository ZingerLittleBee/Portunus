---
status: accepted
---

# Preserve Pending Rule deployment intent

An acknowledgement timeout does not prove that a Client failed to activate a Rule, so the server retains that Rule as durable Pending deployment intent. The timeout response identifies the Rule and its Pending state. A valid late acknowledgement may still transition it to Active or Failed, and Client reconnect or server restart replays Pending Rules as well as previously Active Rules. Repeated deployment of the same Rule Identifier is idempotent.

Pending ends only through a confirmed activation outcome, explicit retirement, or an authorization cascade. The server does not silently delete a timed-out Rule because doing so could hide a Rule that activated on the Client while its acknowledgement was lost. A push whose outbound send provably never left the server is treated the same way: the Rule stays Pending and reconnect replay redeploys it, so send failure and acknowledgement timeout share one outcome instead of the current delete-on-send-failure special case.

Every retirement cause uses one fail-closed lifecycle operation, including an explicit operator request, Grant replacement or revocation, and User deletion. The operation durably deletes the Rule and any last-Rule owner-cap state in one transaction, clears its in-memory index and derived statistics, then converges the connected Client. Retirement is a hard delete; the legacy `removed` state value, which no production path writes, is dropped from the schema's allowed states. An offline Client needs no transport action; an online Client must confirm removal or have the exact affected session disconnected. A failed removal notification never rolls back the durable deletion, because restoring desired state could reintroduce authorization that the initiating operation already removed.

An explicit activation failure is different from an acknowledgement timeout. The Rule remains present as Failed with its structured reason, continues to reserve its listen range, and is not automatically replayed. An operator may retire it or explicitly retry the same Rule Identifier. Retry revalidates current authorization, Client capabilities, and overlap constraints before starting a new Pending deployment attempt; it does not mint a replacement Rule Identifier.

The persisted Rule definition represents desired presence, while deployment status belongs to a separately correlated Deployment Attempt. Initial push, explicit retry, and reconnect replay each persist a fresh attempt identifier before sending to the Client. A status update applies only when its Rule Identifier, Client Identifier, and attempt identifier match the current attempt; status from a superseded attempt or session is ignored. Active and Pending Rules begin a new attempt after reconnect, while Failed Rules wait for explicit retry. The existing wire request identifier provides the attempt correlation, so this model requires no edge protocol change.
