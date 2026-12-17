//! Approval flow state (AGENTIC.md §3.4–§3.6, Stage A2):
//! grant requests, approved grants with expiry / use counts,
//! standing denials, and the append-only state file that
//! keeps revocations revoked across daemon restarts.
//!
//! The rules this module encodes:
//!
//! - **Attenuation**: an approval may only narrow what was
//!   requested — approved grants ⊆ requested grants (file
//!   roots prefix-confined), approved duration ≤ requested
//!   duration. The approver can give less, never more.
//! - **Durations**: `once` (one matching use), a number of
//!   seconds, or session (until revoke or daemon restart).
//!   Approved grants are session-scoped state and are
//!   **never persisted**; a restart drops them and the
//!   agent asks again. No silent renewal.
//! - **Persistence**: identity revocations, standing
//!   denials ("never"), and grant revocations append to a
//!   JSON-lines state file and reload at startup, so a
//!   restart does not un-revoke. A malformed existing state
//!   file is a startup error; a runtime append failure is
//!   counted and surfaced, never blocks a request (the same
//!   discipline as audit drops).

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::caps::Grant;
use crate::identity::now_unix;

/// How long an approval lasts. Ordering is by generosity:
/// `Once` < `Secs(n)` < `Session`, so the effective
/// duration of an approval is the *minimum* of what was
/// requested and what the approver chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ttl {
    /// One matching use, then gone (`uses_left: 1`).
    Once,
    /// This many seconds from approval.
    Secs(u64),
    /// Until revoked or the daemon restarts.
    Session,
}

impl Ttl {
    /// Parse a `ttl_secs` param: absent/null is session, the
    /// string `"once"` (or `0`) is once, a positive integer
    /// is seconds. Anything else is invalid. (The approval
    /// card's duration choices are once / 1 hour / until
    /// Friday / never; the first three arrive here, "never"
    /// is a decision, not a duration.)
    pub fn parse(params: &Value) -> Result<Ttl, String> {
        // `once: true` and `ttl: "once"` are accepted aliases
        // so card implementations have one obvious spelling
        // each; `ttl_secs` is the canonical field.
        if params.get("once").and_then(Value::as_bool) == Some(true)
            || params.get("ttl").and_then(Value::as_str) == Some("once")
        {
            return Ok(Ttl::Once);
        }
        match params.get("ttl_secs") {
            None | Some(Value::Null) => Ok(Ttl::Session),
            Some(Value::String(text)) if text == "once" => Ok(Ttl::Once),
            Some(value) => match value.as_u64() {
                Some(0) => Ok(Ttl::Once),
                // Cap at ~10 years: beyond that is a typo or
                // an overflow attempt, not a duration.
                Some(secs) if secs <= 10 * 365 * 86_400 => Ok(Ttl::Secs(secs)),
                _ => Err(
                    "ttl_secs must be \"once\", a positive integer of seconds, or null".to_string(),
                ),
            },
        }
    }

    /// The narrower of two durations (attenuation).
    pub fn narrow(self, other: Ttl) -> Ttl {
        match (self, other) {
            (Ttl::Once, _) | (_, Ttl::Once) => Ttl::Once,
            (Ttl::Secs(a), Ttl::Secs(b)) => Ttl::Secs(a.min(b)),
            (Ttl::Secs(secs), Ttl::Session) | (Ttl::Session, Ttl::Secs(secs)) => Ttl::Secs(secs),
            (Ttl::Session, Ttl::Session) => Ttl::Session,
        }
    }

    /// Wire form for `ttl_secs` fields: `"once"`, seconds,
    /// or null for session.
    pub fn to_json(&self) -> Value {
        match self {
            Ttl::Once => json!("once"),
            Ttl::Secs(secs) => json!(secs),
            Ttl::Session => Value::Null,
        }
    }

    /// `(expires_at, uses_left)` this duration mints at
    /// approval time `now` (Unix seconds).
    pub fn mint(&self, now: i64) -> (Option<i64>, Option<u64>) {
        match self {
            Ttl::Once => (None, Some(1)),
            Ttl::Secs(secs) => (Some(now.saturating_add(*secs as i64)), None),
            Ttl::Session => (None, None),
        }
    }
}

/// One live approved grant on a principal. Session-scoped:
/// held in memory only, never written to the state file.
#[derive(Clone, Debug)]
pub struct ApprovedGrant {
    pub grant: Grant,
    /// Unix seconds; `None` is session or once.
    pub expires_at: Option<i64>,
    /// Remaining matching uses; `None` is unlimited.
    pub uses_left: Option<u64>,
    pub approved_by: String,
    pub approved_at: i64,
    pub request_id: String,
    /// The sweeper has audit-logged this grant's expiry
    /// (once), so expiry is visible in the log even if the
    /// agent never tries to use it again.
    pub expiry_audited: bool,
}

impl ApprovedGrant {
    pub fn live_at(&self, now: i64) -> bool {
        self.uses_left != Some(0) && self.expires_at.is_none_or(|expiry| now < expiry)
    }

    pub fn expired_at(&self, now: i64) -> bool {
        self.expires_at.is_some_and(|expiry| now >= expiry)
    }
}

/// One open grant request awaiting a decision.
#[derive(Clone, Debug)]
pub struct PendingRequest {
    pub request_id: String,
    pub principal: String,
    pub grants: Vec<Grant>,
    /// Agent-supplied text for the approval card. Marked as
    /// such wherever it renders; never trusted.
    pub reason: String,
    pub ttl: Ttl,
    pub requested_at: i64,
    /// Unix seconds after which the request times out.
    pub deadline: i64,
}

impl PendingRequest {
    pub fn grant_strings(&self) -> Vec<String> {
        self.grants.iter().map(Grant::as_str).collect()
    }

    /// The shape pushed to approvers (`grant.requested`)
    /// and listed by `grant.pending`.
    pub fn to_json(&self) -> Value {
        json!({
            "request_id": self.request_id,
            "principal": self.principal,
            "grants": self.grant_strings(),
            "reason": self.reason,
            "ttl_secs": self.ttl.to_json(),
            "requested_at": self.requested_at,
            "deadline": self.deadline,
        })
    }
}

/// Identity of a grant set for standing-denial and
/// rate-limit matching: same principal + same set of grant
/// strings, order-insensitive.
pub fn grant_set_key(grants: &[Grant]) -> String {
    let mut strings: Vec<String> = grants.iter().map(Grant::as_str).collect();
    strings.sort();
    strings.dedup();
    strings.join("\n")
}

/// What the state file remembered across a restart.
#[derive(Debug, Default)]
pub struct LoadedState {
    /// Principals whose identity revocation persists.
    pub revoked_principals: HashSet<String>,
    /// `(principal, grant_set_key)` standing denials.
    pub standing_denials: HashSet<(String, String)>,
    /// `(principal, grant string)` grant revocations, in
    /// file order. Approved grants are not persisted, so
    /// these are the record that a grant was taken away;
    /// a fresh human approval after restart supersedes one.
    pub grant_revocations: Vec<(String, String)>,
}

/// Append-only JSON-lines state file. Appends open the file
/// each time (revocations are rare; robustness beats speed)
/// and never fail the caller: a write error increments the
/// dropped counter, surfaced in `audit.list` metadata.
pub struct StateStore {
    path: Option<PathBuf>,
    dropped: Mutex<u64>,
}

impl StateStore {
    /// No state file: revocations are runtime-only (the
    /// pre-A2 behaviour, still available for dev bring-up).
    pub fn none() -> StateStore {
        StateStore {
            path: None,
            dropped: Mutex::new(0),
        }
    }

    /// Load an existing state file (missing file = empty
    /// state; malformed existing file = startup error) and
    /// remember the path for appends. The parent directory
    /// must exist: the operator asked for persistence, and
    /// silently running without it is the failure this file
    /// exists to prevent.
    pub fn load(path: &Path) -> Result<(StateStore, LoadedState), String> {
        let mut loaded = LoadedState::default();
        match std::fs::read_to_string(path) {
            Ok(text) => {
                for (index, line) in text.lines().enumerate() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let record: Value = serde_json::from_str(line).map_err(|e| {
                        format!(
                            "state file {} line {}: not valid JSON: {e}",
                            path.display(),
                            index + 1
                        )
                    })?;
                    apply_record(&mut loaded, &record).map_err(|e| {
                        format!("state file {} line {}: {e}", path.display(), index + 1)
                    })?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // First run with this path: create it now so
                // an unwritable location fails at startup,
                // not at first revocation.
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .map_err(|e| format!("cannot create state file {}: {e}", path.display()))?;
            }
            Err(e) => {
                return Err(format!("cannot read state file {}: {e}", path.display()));
            }
        }
        Ok((
            StateStore {
                path: Some(path.to_path_buf()),
                dropped: Mutex::new(0),
            },
            loaded,
        ))
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.lock().map(|d| *d).unwrap_or(0)
    }

    fn append(&self, record: Value) {
        let Some(path) = &self.path else {
            return;
        };
        let result = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| writeln!(file, "{record}").and_then(|()| file.flush()));
        if result.is_err() {
            if let Ok(mut dropped) = self.dropped.lock() {
                *dropped += 1;
            }
        }
    }

    pub fn record_identity_revoke(&self, principal: &str) {
        self.append(json!({
            "type": "identity_revoke",
            "principal": principal,
            "ts": now_unix(),
        }));
    }

    pub fn record_standing_denial(&self, principal: &str, grants: &[Grant]) {
        self.append(json!({
            "type": "standing_denial",
            "principal": principal,
            "grants": grants.iter().map(Grant::as_str).collect::<Vec<_>>(),
            "ts": now_unix(),
        }));
    }

    pub fn record_grant_revoke(&self, principal: &str, grant: &Grant) {
        self.append(json!({
            "type": "grant_revoke",
            "principal": principal,
            "grant": grant.as_str(),
            "ts": now_unix(),
        }));
    }
}

fn apply_record(loaded: &mut LoadedState, record: &Value) -> Result<(), String> {
    let principal = record
        .get("principal")
        .and_then(Value::as_str)
        .ok_or("record has no \"principal\"")?
        .to_string();
    match record.get("type").and_then(Value::as_str) {
        Some("identity_revoke") => {
            loaded.revoked_principals.insert(principal);
        }
        Some("standing_denial") => {
            let grants = parse_grant_strings(record.get("grants"))?;
            loaded
                .standing_denials
                .insert((principal, grant_set_key(&grants)));
        }
        Some("grant_revoke") => {
            let grant = record
                .get("grant")
                .and_then(Value::as_str)
                .ok_or("grant_revoke record has no \"grant\"")?;
            // Validate it parses; store the canonical string.
            let grant = Grant::parse(grant)?;
            loaded.grant_revocations.push((principal, grant.as_str()));
        }
        other => return Err(format!("unknown record type {other:?}")),
    }
    Ok(())
}

fn parse_grant_strings(value: Option<&Value>) -> Result<Vec<Grant>, String> {
    let items = value
        .and_then(Value::as_array)
        .ok_or("record \"grants\" must be an array")?;
    items
        .iter()
        .map(|item| {
            let text = item.as_str().ok_or("grant entries must be strings")?;
            Grant::parse(text)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_parse_and_narrow() {
        assert_eq!(Ttl::parse(&json!({})).unwrap(), Ttl::Session);
        assert_eq!(
            Ttl::parse(&json!({"ttl_secs": null})).unwrap(),
            Ttl::Session
        );
        assert_eq!(Ttl::parse(&json!({"ttl_secs": "once"})).unwrap(), Ttl::Once);
        assert_eq!(Ttl::parse(&json!({"ttl_secs": 0})).unwrap(), Ttl::Once);
        assert_eq!(Ttl::parse(&json!({"once": true})).unwrap(), Ttl::Once);
        assert_eq!(
            Ttl::parse(&json!({"ttl_secs": 3600})).unwrap(),
            Ttl::Secs(3600)
        );
        assert!(Ttl::parse(&json!({"ttl_secs": -5})).is_err());
        assert!(Ttl::parse(&json!({"ttl_secs": "forever"})).is_err());
        assert!(Ttl::parse(&json!({"ttl_secs": 999_999_999_999u64})).is_err());

        // Attenuation: approver can only narrow.
        assert_eq!(Ttl::Secs(3600).narrow(Ttl::Session), Ttl::Secs(3600));
        assert_eq!(Ttl::Session.narrow(Ttl::Secs(60)), Ttl::Secs(60));
        assert_eq!(Ttl::Secs(3600).narrow(Ttl::Secs(60)), Ttl::Secs(60));
        assert_eq!(Ttl::Secs(60).narrow(Ttl::Once), Ttl::Once);
        assert_eq!(Ttl::Once.narrow(Ttl::Session), Ttl::Once);

        assert_eq!(Ttl::Once.mint(1000), (None, Some(1)));
        assert_eq!(Ttl::Secs(60).mint(1000), (Some(1060), None));
        assert_eq!(Ttl::Session.mint(1000), (None, None));
    }

    #[test]
    fn grant_set_key_order_insensitive() {
        let a = vec![Grant::ProcessRun, Grant::SystemRead];
        let b = vec![Grant::SystemRead, Grant::ProcessRun, Grant::ProcessRun];
        assert_eq!(grant_set_key(&a), grant_set_key(&b));
        assert_ne!(grant_set_key(&a), grant_set_key(&[Grant::ProcessRun]));
    }

    #[test]
    fn state_file_round_trip_and_malformed() {
        let dir =
            std::env::temp_dir().join(format!("rust-services-state-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.ndjson");
        let _ = std::fs::remove_file(&path);

        let (store, loaded) = StateStore::load(&path).unwrap();
        assert!(loaded.revoked_principals.is_empty());
        store.record_identity_revoke("agent:gone");
        store.record_standing_denial("agent:noisy", &[Grant::ProcessRun]);
        store.record_grant_revoke("agent:hello-nurse", &Grant::SystemRead);
        assert_eq!(store.dropped(), 0);

        let (_store, loaded) = StateStore::load(&path).unwrap();
        assert!(loaded.revoked_principals.contains("agent:gone"));
        assert!(loaded.standing_denials.contains(&(
            "agent:noisy".to_string(),
            grant_set_key(&[Grant::ProcessRun])
        )));
        assert_eq!(
            loaded.grant_revocations,
            vec![("agent:hello-nurse".to_string(), "system:read".to_string())]
        );

        // Malformed existing file is a startup error.
        std::fs::write(&path, "not json\n").unwrap();
        assert!(StateStore::load(&path).is_err());
        std::fs::write(&path, "{\"type\":\"mystery\",\"principal\":\"x\"}\n").unwrap();
        assert!(StateStore::load(&path).is_err());

        // Write failure is counted, never propagated: point
        // the store at a path whose parent vanishes... the
        // open-per-append design fails when the path becomes
        // a directory.
        let dirpath = dir.join("as-dir");
        std::fs::create_dir_all(&dirpath).unwrap();
        let store = StateStore {
            path: Some(dirpath),
            dropped: Mutex::new(0),
        };
        store.record_identity_revoke("agent:gone");
        assert_eq!(store.dropped(), 1);
    }
}
