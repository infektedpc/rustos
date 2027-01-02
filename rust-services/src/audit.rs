//! The audit log: every act, visible (AGENTIC.md §10).
//!
//! In an agentic OS the human must be able to see what every
//! principal — human, component, agent, task — asked for and
//! what happened, denials first-class. Every hello outcome
//! and every services request appends one entry:
//!
//! ```json
//! {"seq":413,"ts":"2026-12-16T23:52:03+00:00",
//!  "principal":"agent:hello-nurse","act":"services",
//!  "method":"files.write","path":"/home/operator/notes.txt",
//!  "data_bytes":128,"result":"denied","code":"denied",
//!  "prev_hash":"…","hash":"…"}
//! ```
//!
//! Entries are **hash-chained**: each carries the SHA-256 of
//! the previous entry, so tampering with history is evident
//! (cheap now, painful to retrofit). Redaction is by
//! whitelist, per method: paths and argv are logged (the
//! human needs to see *what* was touched); file contents and
//! process input are byte counts only, never contents.
//! Unknown methods log no params, so a secret smuggled into
//! params cannot reach the log. Tokens are never logged.
//!
//! Storage is a bounded in-memory ring plus an optional
//! append-only NDJSON file (`--audit-log`). Audit writes
//! never block or fail a request: a file write error is
//! counted as a drop and surfaced in `audit.list` metadata.
//! `audit:read` sees only the caller's own entries;
//! `audit:read:all` sees everyone's.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use serde_json::{json, Map, Value};

use crate::identity::{iso8601_utc, now_unix};
use crate::sha256::{hex, sha256};

/// Entries kept in memory. Older entries are evicted
/// (counted; still in the file if one is configured).
pub const AUDIT_RING_CAPACITY: usize = 4096;

/// Longest string kept verbatim in a params summary.
const MAX_SUMMARY_STRING: usize = 512;
/// Most argv entries kept in a summary.
const MAX_SUMMARY_ARGV: usize = 64;
/// prev_hash of the first entry.
const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

struct AuditInner {
    ring: VecDeque<Value>,
    next_seq: u64,
    last_hash: String,
    /// Entries evicted from a full ring.
    evicted: u64,
    /// File writes that failed. The request still succeeded
    /// or failed on its own merits; this count is how the
    /// human learns the file has holes.
    dropped: u64,
    file: Option<File>,
}

/// The daemon-wide audit log. Recording takes a short lock
/// and never propagates errors to the request path.
pub struct AuditLog {
    inner: Mutex<AuditInner>,
}

impl AuditLog {
    /// In-memory only.
    pub fn new() -> AuditLog {
        AuditLog {
            inner: Mutex::new(AuditInner {
                ring: VecDeque::new(),
                next_seq: 1,
                last_hash: GENESIS_HASH.to_string(),
                evicted: 0,
                dropped: 0,
                file: None,
            }),
        }
    }

    /// In-memory ring plus an append-only NDJSON file.
    /// Failing to open the file is a startup error: the
    /// operator asked for a durable audit trail, and silently
    /// running without one is exactly the failure this log
    /// exists to prevent. (Runtime write failures after a
    /// successful open are counted as drops instead.)
    pub fn with_file(path: &Path) -> std::io::Result<AuditLog> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let log = AuditLog::new();
        if let Ok(mut inner) = log.inner.lock() {
            inner.file = Some(file);
        }
        Ok(log)
    }

    /// Append one entry. `result` is `"ok"` or an error code;
    /// denial-class codes (`denied`, `expired`, `revoked`)
    /// record `result:"denied"` with the specific `code`, per
    /// AGENTIC.md §10. `summary` fields (from
    /// [`summarize_params`]) are flattened into the entry.
    /// Never fails the caller.
    pub fn record(
        &self,
        principal: Option<&str>,
        method: Option<&str>,
        result: &str,
        summary: Value,
    ) {
        let Ok(mut inner) = self.inner.lock() else {
            return; // poisoned: audit must not take the daemon down
        };
        let mut entry = Map::new();
        entry.insert("seq".to_string(), json!(inner.next_seq));
        entry.insert("ts".to_string(), json!(iso8601_utc(now_unix())));
        entry.insert(
            "principal".to_string(),
            principal.map_or(Value::Null, |p| json!(p)),
        );
        entry.insert("act".to_string(), json!("services"));
        entry.insert(
            "method".to_string(),
            method.map_or(Value::Null, |m| json!(m)),
        );
        if let Value::Object(fields) = summary {
            for (key, value) in fields {
                entry.insert(key, value);
            }
        }
        if result == "ok" {
            entry.insert("result".to_string(), json!("ok"));
        } else {
            let class = if matches!(
                result,
                "denied" | "expired" | "revoked" | "rate_limited" | "timeout"
            ) {
                "denied"
            } else {
                "error"
            };
            entry.insert("result".to_string(), json!(class));
            entry.insert("code".to_string(), json!(result));
        }
        entry.insert("prev_hash".to_string(), json!(inner.last_hash));
        let hash = entry_hash(&entry);
        entry.insert("hash".to_string(), json!(hash));
        inner.last_hash = hash;
        inner.next_seq += 1;

        let entry = Value::Object(entry);
        if let Some(file) = inner.file.as_mut() {
            if writeln!(file, "{entry}")
                .and_then(|()| file.flush())
                .is_err()
            {
                inner.dropped += 1;
            }
        }
        if inner.ring.len() >= AUDIT_RING_CAPACITY {
            inner.ring.pop_front();
            inner.evicted += 1;
        }
        inner.ring.push_back(entry);
    }

    /// Entries for `audit.list`. `only_principal` restricts
    /// to one principal's own entries (`audit:read`); `None`
    /// is everyone's (`audit:read:all`). With `since_seq`,
    /// the first `limit` matching entries after it (polling);
    /// without, the most recent `limit`. Oldest first either
    /// way. Drop/eviction counts ride along so holes in the
    /// record are visible, never silent.
    pub fn list(
        &self,
        limit: usize,
        since_seq: Option<u64>,
        only_principal: Option<&str>,
    ) -> Value {
        let Ok(inner) = self.inner.lock() else {
            return json!({"entries": [], "dropped": 0, "evicted": 0,
                          "capacity": AUDIT_RING_CAPACITY, "next_seq": 0});
        };
        let matching: Vec<&Value> = inner
            .ring
            .iter()
            .filter(|entry| match only_principal {
                Some(principal) => entry["principal"].as_str() == Some(principal),
                None => true,
            })
            .collect();
        let entries: Vec<Value> = match since_seq {
            Some(since) => matching
                .into_iter()
                .filter(|entry| entry["seq"].as_u64().is_some_and(|seq| seq > since))
                .take(limit)
                .cloned()
                .collect(),
            None => {
                let skip = matching.len().saturating_sub(limit);
                matching.into_iter().skip(skip).cloned().collect()
            }
        };
        json!({
            "entries": entries,
            "dropped": inner.dropped,
            "evicted": inner.evicted,
            "capacity": AUDIT_RING_CAPACITY,
            "next_seq": inner.next_seq,
        })
    }
}

impl Default for AuditLog {
    fn default() -> Self {
        AuditLog::new()
    }
}

/// Hash of an entry (without its `hash` field): SHA-256 over
/// the canonical JSON — keys sorted, no whitespace — which
/// includes `prev_hash`, chaining each entry to its
/// predecessor.
fn entry_hash(entry: &Map<String, Value>) -> String {
    let canonical: BTreeMap<&String, &Value> = entry
        .iter()
        .filter(|(key, _)| key.as_str() != "hash")
        .collect();
    let text = serde_json::to_string(&canonical).unwrap_or_default();
    hex(&sha256(text.as_bytes()))
}

/// Verify a run of entries (e.g. from `audit.list` or the
/// audit file): every hash recomputes, and every `prev_hash`
/// matches the previous entry's `hash`. The first entry's
/// `prev_hash` points outside the run (ring eviction, file
/// rotation) and is not checked against anything — its own
/// hash still covers it, so it cannot be forged after the
/// fact without breaking the entry itself.
pub fn verify_chain(entries: &[Value]) -> bool {
    let mut previous_hash: Option<&str> = None;
    for entry in entries {
        let Some(object) = entry.as_object() else {
            return false;
        };
        let Some(hash) = object.get("hash").and_then(Value::as_str) else {
            return false;
        };
        if entry_hash(object) != hash {
            return false;
        }
        if let Some(previous) = previous_hash {
            if object.get("prev_hash").and_then(Value::as_str) != Some(previous) {
                return false;
            }
        }
        previous_hash = Some(hash);
    }
    true
}

/// Redacted params summary for one request, whitelisted per
/// method and flattened into the audit entry. Content-bearing
/// params (`data_base64`) become byte counts; everything not
/// listed here is dropped.
pub fn summarize_params(method: &str, params: &Value) -> Value {
    match method {
        "files.list" | "files.stat" => json!({"path": summary_str(params, "path")}),
        "files.read" => json!({
            "path": summary_str(params, "path"),
            "max_bytes": params.get("max_bytes").and_then(Value::as_u64),
        }),
        "files.write" => json!({
            "path": summary_str(params, "path"),
            "data_bytes": data_bytes(params),
        }),
        "process.run" => json!({
            "argv": summary_argv(params),
            "cwd": summary_str(params, "cwd"),
            "pty": params.get("pty").and_then(Value::as_bool).unwrap_or(false),
            "stdin": params.get("stdin").and_then(Value::as_bool).unwrap_or(false),
        }),
        "process.input" => json!({
            "handle": params.get("handle").and_then(Value::as_u64),
            "data_bytes": data_bytes(params),
        }),
        "process.resize" => json!({
            "handle": params.get("handle").and_then(Value::as_u64),
            "cols": params.get("cols").and_then(Value::as_u64),
            "rows": params.get("rows").and_then(Value::as_u64),
        }),
        "process.kill" => json!({
            "handle": params.get("handle").and_then(Value::as_u64),
        }),
        // "target", not "principal": the entry's principal is
        // the actor; this is who they acted on.
        "identity.revoke" => json!({"target": summary_str(params, "principal")}),
        // Approval flow (Stage A2). Grants and the reason
        // are logged: the human must see what was asked and
        // why. The reason is agent-supplied text meant for
        // the approval card, truncated like any summary
        // string; it is never a credential channel (tokens
        // are not params here).
        "grant.request" => json!({
            "grants": summary_grants(params),
            "reason": summary_str(params, "reason"),
            "ttl_secs": summary_ttl(params),
        }),
        "grant.decide" => json!({
            "request_id": summary_str(params, "request_id"),
            "decision": summary_str(params, "decision"),
            "grants": summary_grants(params),
            "ttl_secs": summary_ttl(params),
        }),
        "grant.list" => json!({"target": summary_str(params, "principal")}),
        "grant.revoke" => json!({
            "target": summary_str(params, "principal"),
            "grant": summary_str(params, "grant"),
        }),
        "audit.list" => json!({
            "limit": params.get("limit").and_then(Value::as_u64),
            "since_seq": params.get("since_seq").and_then(Value::as_u64),
        }),
        // system.info, process.list, seat.info, identity.list,
        // services.describe take no params worth logging, and
        // unknown methods get nothing: params we do not
        // understand may contain anything.
        _ => json!({}),
    }
}

fn summary_grants(params: &Value) -> Value {
    match params.get("grants").and_then(Value::as_array) {
        Some(grants) => json!(grants
            .iter()
            .take(32)
            .map(|grant| match grant.as_str() {
                Some(text) => json!(truncate(text)),
                None => Value::Null,
            })
            .collect::<Vec<_>>()),
        None => Value::Null,
    }
}

/// `ttl_secs` as sent: seconds, `"once"`, or null/absent
/// (session). Anything else summarizes as null — the
/// request itself was rejected as invalid.
fn summary_ttl(params: &Value) -> Value {
    match params.get("ttl_secs") {
        Some(Value::String(text)) if text == "once" => json!("once"),
        Some(value) => value.as_u64().map_or(Value::Null, |secs| json!(secs)),
        None => Value::Null,
    }
}

fn summary_str(params: &Value, name: &str) -> Value {
    match params.get(name).and_then(Value::as_str) {
        Some(text) => json!(truncate(text)),
        None => Value::Null,
    }
}

fn summary_argv(params: &Value) -> Value {
    match params.get("argv").and_then(Value::as_array) {
        Some(argv) => {
            let mut out: Vec<Value> = argv
                .iter()
                .take(MAX_SUMMARY_ARGV)
                .map(|entry| match entry.as_str() {
                    Some(text) => json!(truncate(text)),
                    None => Value::Null,
                })
                .collect();
            if argv.len() > MAX_SUMMARY_ARGV {
                out.push(json!(format!("… {} more", argv.len() - MAX_SUMMARY_ARGV)));
            }
            json!(out)
        }
        None => Value::Null,
    }
}

/// Decoded byte count of a `data_base64` param, computed from
/// the encoded length and padding without decoding (and
/// without ever touching the content). `null` when absent or
/// not a string.
fn data_bytes(params: &Value) -> Value {
    match params.get("data_base64").and_then(Value::as_str) {
        Some(encoded) => {
            let padding = encoded.bytes().rev().take_while(|&b| b == b'=').count();
            let bytes = (encoded.len() / 4) * 3;
            json!(bytes.saturating_sub(padding))
        }
        None => Value::Null,
    }
}

fn truncate(text: &str) -> String {
    if text.len() <= MAX_SUMMARY_STRING {
        return text.to_string();
    }
    let mut end = MAX_SUMMARY_STRING;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_redacts_content() {
        let secret_b64 = crate::base64::encode(b"TOPSECRET-CONTENT");
        let summary = summarize_params(
            "files.write",
            &json!({"path": "/tmp/x", "data_base64": secret_b64, "token": "hunter2"}),
        );
        assert_eq!(summary["path"], "/tmp/x");
        assert_eq!(summary["data_bytes"], 17);
        let text = summary.to_string();
        assert!(!text.contains("TOPSECRET"));
        assert!(!text.contains(&secret_b64));
        assert!(!text.contains("hunter2"));

        let summary = summarize_params(
            "process.input",
            &json!({"handle": 3, "data_base64": secret_b64}),
        );
        assert_eq!(summary["handle"], 3);
        assert_eq!(summary["data_bytes"], 17);
        assert!(!summary.to_string().contains(&secret_b64));

        // Unknown methods log no params at all.
        let summary = summarize_params("evil.method", &json!({"token": "hunter2"}));
        assert_eq!(summary, json!({}));
    }

    #[test]
    fn summary_covers_grant_flow() {
        let summary = summarize_params(
            "grant.request",
            &json!({"grants": ["process:run"], "reason": "run the tests",
                    "ttl_secs": 3600, "token": "hunter2"}),
        );
        assert_eq!(summary["grants"], json!(["process:run"]));
        assert_eq!(summary["reason"], "run the tests");
        assert_eq!(summary["ttl_secs"], 3600);
        assert!(!summary.to_string().contains("hunter2"));

        let summary = summarize_params(
            "grant.decide",
            &json!({"request_id": "req-1", "decision": "never"}),
        );
        assert_eq!(summary["request_id"], "req-1");
        assert_eq!(summary["decision"], "never");
        assert!(summary["grants"].is_null());

        let summary = summarize_params(
            "grant.revoke",
            &json!({"principal": "agent:a", "grant": "system:read"}),
        );
        assert_eq!(summary["target"], "agent:a");
        assert_eq!(summary["grant"], "system:read");
    }

    #[test]
    fn summary_keeps_argv_and_path() {
        let summary = summarize_params(
            "process.run",
            &json!({"argv": ["/bin/echo", "hi"], "cwd": "/tmp", "pty": true}),
        );
        assert_eq!(summary["argv"], json!(["/bin/echo", "hi"]));
        assert_eq!(summary["cwd"], "/tmp");
        assert_eq!(summary["pty"], true);
    }

    #[test]
    fn entry_shape_chain_and_filtering() {
        let log = AuditLog::new();
        log.record(Some("agent:hello-nurse"), Some("hello"), "ok", json!({}));
        log.record(
            Some("agent:hello-nurse"),
            Some("files.write"),
            "denied",
            json!({"path": "/etc/x", "data_bytes": 3}),
        );
        log.record(
            Some("operator@seat0"),
            Some("identity.revoke"),
            "ok",
            json!({"target": "agent:hello-nurse"}),
        );
        log.record(None, Some("hello"), "denied", json!({}));

        let all = log.list(100, None, None);
        let entries = all["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0]["seq"], 1);
        assert_eq!(entries[0]["principal"], "agent:hello-nurse");
        assert_eq!(entries[0]["act"], "services");
        assert_eq!(entries[0]["result"], "ok");
        assert!(entries[0].get("code").is_none());
        assert_eq!(entries[0]["prev_hash"], GENESIS_HASH);
        assert!(entries[0]["ts"].as_str().unwrap().ends_with("+00:00"));
        assert_eq!(entries[1]["result"], "denied");
        assert_eq!(entries[1]["code"], "denied");
        assert_eq!(entries[1]["path"], "/etc/x");
        assert_eq!(entries[1]["prev_hash"], entries[0]["hash"]);
        assert!(entries[3]["principal"].is_null());
        assert_eq!(all["dropped"], 0);
        assert_eq!(all["next_seq"], 5);
        assert!(verify_chain(entries));

        // Tampering breaks verification.
        let mut tampered = entries.clone();
        tampered[1]["result"] = json!("ok");
        assert!(!verify_chain(&tampered));
        let mut reordered = entries.clone();
        reordered.swap(1, 2);
        assert!(!verify_chain(&reordered));

        // Own-entries filtering (audit:read).
        let own = log.list(100, None, Some("agent:hello-nurse"));
        assert_eq!(own["entries"].as_array().unwrap().len(), 2);

        // Most-recent and polling windows.
        let recent = log.list(2, None, None);
        let seqs: Vec<u64> = recent["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, vec![3, 4]);
        let since = log.list(2, Some(1), None);
        let seqs: Vec<u64> = since["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, vec![2, 3]);
    }
}
