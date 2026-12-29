//! The daemon: a Unix stream socket, one thread per
//! connection, one principal registry, one audit log.
//!
//! rustos is an agentic OS (AGENTIC.md §3): human sessions,
//! components, agents, and tasks are all principals in the
//! registry, and every one of them comes through the same
//! hello, the same dispatch, and the same capability gate.
//! No back door, no ambient authority.
//!
//! Connection lifecycle:
//!
//! 1. First line must be a hello with a known token. Unknown
//!    token, expired principal, revoked principal, missing
//!    hello, wrong version, garbage — one error reply, then
//!    the connection closes. Every outcome is audit-logged.
//! 2. Then requests, each checked against the principal's
//!    grants. A garbage line after hello gets an `invalid`
//!    error and the connection stays up; an oversize line
//!    closes it. Client input can never panic the daemon.
//! 3. Expiry mid-session: requests are denied with code
//!    `expired` and the connection *stays open*, so the agent
//!    sees why it stopped working and has a re-request path
//!    later (AGENTIC.md §3.6). Revoke is harder: live
//!    connections get a `revoked` error and close, and their
//!    spawned processes are killed.
//! 4. `process.run` streams `process.output` events and a
//!    final `process.exit` on the same connection. On
//!    disconnect, that connection's processes are killed.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::approval::{grant_set_key, ApprovedGrant, PendingRequest, StateStore, Ttl};
use crate::audit::{summarize_params, AuditLog};
use crate::base64;
use crate::caps::{Capabilities, Grant};
use crate::identity::{now_unix, Identity, IdentityKind, TokenProof};
use crate::protocol::{
    check_version, event, reply_err, reply_ok, ParsedConfig, SvcError, MAX_LINE_BYTES,
    PROTOCOL_VERSION,
};
use crate::services;

/// Concurrent `process.run` children allowed per connection.
pub const MAX_PROCESSES_PER_CONNECTION: usize = 8;

/// Default seconds a grant request stays pending before it
/// times out (configurable; see `Auth`).
pub const DEFAULT_GRANT_PENDING_TIMEOUT_SECS: u64 = 300;

/// Default seconds before an identical grant request may be
/// re-asked after a plain denial (configurable; see `Auth`).
pub const DEFAULT_GRANT_REREQUEST_RATE_LIMIT_SECS: u64 = 60;

/// Open grant requests allowed per principal at once. Cards
/// are meant to be rare and meaningful (AGENTIC.md §3.5);
/// a principal flooding the approver is rate-limited.
pub const MAX_PENDING_PER_PRINCIPAL: usize = 16;

/// Largest `process.input` payload accepted in one request. Input
/// is keystrokes/paste, not a file-transfer channel.
pub const MAX_PROCESS_INPUT_BYTES: usize = 256 * 1024;

nix::ioctl_write_ptr_bad!(tiocswinsz, nix::libc::TIOCSWINSZ, nix::pty::Winsize);

/// One running child on a connection. `input` is the pipe write
/// end (pipe mode with `stdin:true`) or a PTY master clone (PTY
/// mode); `pty_master` is kept separately for TIOCSWINSZ.
struct ProcessEntry {
    pid: u32,
    input: Option<Arc<Mutex<File>>>,
    /// `process.input {eof:true}` already closed the input:
    /// distinguishes "stdin was closed on purpose" from
    /// "started without stdin" in the error a later
    /// `process.input` gets.
    input_closed: bool,
    pty_master: Option<OwnedFd>,
}

type ProcessTable = Arc<Mutex<HashMap<u64, ProcessEntry>>>;

/// Shared writer half of a connection: request replies and
/// process-output events interleave on the same stream.
type Writer = Arc<Mutex<UnixStream>>;

/// Who may connect, and where the audit trail goes. Built by
/// main.rs from flags; `serve` turns it into the registry.
#[derive(Default)]
pub struct Auth {
    pub config: ParsedConfig,
    pub dev_token: Option<String>,
    pub audit_log: Option<PathBuf>,
    /// Append-only state file for revocations and standing
    /// denials (Stage A2). `None` = runtime-only.
    pub state_file: Option<PathBuf>,
    /// Grant-request pending timeout; `None` = default.
    pub grant_pending_timeout_secs: Option<u64>,
    /// Re-request rate limit after a plain denial;
    /// `None` = default.
    pub grant_rerequest_rate_limit_secs: Option<u64>,
}

/// One live connection, registered under its principal so
/// revoke can reach it: send the `revoked` error, close the
/// socket, kill its processes.
struct LiveConnection {
    id: u64,
    writer: Writer,
    shutdown: UnixStream,
    processes: Weak<Mutex<HashMap<u64, ProcessEntry>>>,
}

/// A principal plus its runtime state. Revocation lives
/// here, not in config; with a state file it persists
/// across restarts (approval.rs). Approved grants also live
/// here — session-scoped, never persisted — and every grant
/// check reads them live, so an approval, expiry, or
/// grant-revoke takes effect on existing connections with
/// no reconnect.
struct PrincipalEntry {
    identity: Identity,
    revoked: AtomicBool,
    live: Mutex<Vec<LiveConnection>>,
    approved: Mutex<Vec<ApprovedGrant>>,
}

impl PrincipalEntry {
    fn principal(&self) -> String {
        self.identity.principal()
    }

    fn live_count(&self) -> usize {
        let Ok(mut live) = self.live.lock() else {
            return 0;
        };
        live.retain(|conn| conn.processes.upgrade().is_some());
        live.len()
    }

    /// Live approved grants at `now` (unexpired, uses left).
    fn live_approved(&self, now: i64) -> Vec<ApprovedGrant> {
        self.approved
            .lock()
            .map(|approved| {
                approved
                    .iter()
                    .filter(|grant| grant.live_at(now))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Config grants + live approved grants: what a request
    /// is actually checked against, recomputed per request.
    fn effective_caps(&self, now: i64) -> Capabilities {
        let extra: Vec<Grant> = self
            .live_approved(now)
            .into_iter()
            .map(|approved| approved.grant)
            .collect();
        self.identity.caps.extended(&extra)
    }

    fn writers(&self) -> Vec<Writer> {
        self.live
            .lock()
            .map(|live| live.iter().map(|conn| Arc::clone(&conn.writer)).collect())
            .unwrap_or_default()
    }
}

/// Daemon-wide state: the principal registry, the audit
/// log, and the approval-flow state, shared by every
/// connection thread.
struct Daemon {
    entries: Vec<Arc<PrincipalEntry>>,
    audit: AuditLog,
    next_conn_id: AtomicU64,
    next_request_id: AtomicU64,
    pending: Mutex<HashMap<String, PendingRequest>>,
    standing_denials: Mutex<HashSet<(String, String)>>,
    /// `(principal, grant_set_key) -> denied_at` for the
    /// re-request rate limit after a plain denial.
    recent_denials: Mutex<HashMap<(String, String), i64>>,
    /// `(principal, grant)` revocations, loaded from and
    /// appended to the state file.
    grant_revocations: Mutex<Vec<(String, String)>>,
    state: StateStore,
    pending_timeout_secs: u64,
    rerequest_rate_limit_secs: u64,
}

impl Daemon {
    fn new(auth: Auth) -> io::Result<Daemon> {
        let mut identities = auth.config.identities;
        if let Some(dev_token) = auth.dev_token {
            // Dev-only everything principal. Named plainly so
            // it is unmistakable in identity.list and audit.
            identities.push(Identity {
                proof: TokenProof::Plain(dev_token),
                name: "dev".to_string(),
                kind: IdentityKind::Human,
                caps: Capabilities::all(),
                expires_at: None,
            });
        }
        for (i, a) in identities.iter().enumerate() {
            for b in &identities[i + 1..] {
                if a.principal() == b.principal()
                    || a.proof.effective_hash_hex() == b.proof.effective_hash_hex()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "principals {} and {} collide (same principal or token); \
                             refusing to start",
                            a.principal(),
                            b.principal()
                        ),
                    ));
                }
            }
        }
        let audit = match &auth.audit_log {
            Some(path) => AuditLog::with_file(path).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("cannot open audit log {}: {e}", path.display()),
                )
            })?,
            None => AuditLog::new(),
        };
        // Persistent revocations / standing denials. A
        // malformed existing state file is a startup error:
        // running with revocations silently forgotten is
        // exactly what the file exists to prevent.
        let (state, loaded) = match &auth.state_file {
            Some(path) => {
                StateStore::load(path).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            }
            None => (StateStore::none(), Default::default()),
        };
        Ok(Daemon {
            entries: identities
                .into_iter()
                .map(|identity| {
                    let revoked = loaded.revoked_principals.contains(&identity.principal());
                    Arc::new(PrincipalEntry {
                        identity,
                        revoked: AtomicBool::new(revoked),
                        live: Mutex::new(Vec::new()),
                        approved: Mutex::new(Vec::new()),
                    })
                })
                .collect(),
            audit,
            next_conn_id: AtomicU64::new(1),
            next_request_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            standing_denials: Mutex::new(loaded.standing_denials),
            recent_denials: Mutex::new(HashMap::new()),
            grant_revocations: Mutex::new(loaded.grant_revocations),
            state,
            pending_timeout_secs: auth
                .grant_pending_timeout_secs
                .unwrap_or(DEFAULT_GRANT_PENDING_TIMEOUT_SECS),
            rerequest_rate_limit_secs: auth
                .grant_rerequest_rate_limit_secs
                .unwrap_or(DEFAULT_GRANT_REREQUEST_RATE_LIMIT_SECS),
        })
    }

    /// Resolve a presented token to its principal. The
    /// presented token is hashed once; every identity —
    /// plain or hashed — is compared without early exit, so
    /// timing does not reveal which prefix matched. (Token
    /// length still leaks for plaintext entries; long random
    /// tokens, see README.)
    fn lookup(&self, presented: &str) -> Option<Arc<PrincipalEntry>> {
        let presented_hash = crate::sha256::hex(&crate::sha256::sha256(presented.as_bytes()));
        let mut found = None;
        for entry in &self.entries {
            if entry.identity.proof.matches(presented, &presented_hash) {
                found = Some(Arc::clone(entry));
            }
        }
        found
    }

    /// Push an event to every live connection of a principal.
    fn push_to_principal(&self, principal: &str, msg: &Value) {
        if let Some(entry) = self.by_principal(principal) {
            for writer in entry.writers() {
                send(&writer, msg);
            }
        }
    }

    /// Push an event to every live connection holding
    /// `agent:approve` (effective grants, read live),
    /// except the excluded principal's own connections: an
    /// approval card must not be dismissible — or even
    /// rendered — by the requester (AGENTIC.md §3.5).
    fn push_to_approvers(&self, exclude_principal: &str, msg: &Value) {
        let now = now_unix();
        for entry in &self.entries {
            if entry.principal() == exclude_principal {
                continue;
            }
            if entry.effective_caps(now).agent_approve() {
                for writer in entry.writers() {
                    send(&writer, msg);
                }
            }
        }
    }

    fn by_principal(&self, principal: &str) -> Option<Arc<PrincipalEntry>> {
        self.entries
            .iter()
            .find(|entry| entry.principal() == principal)
            .cloned()
    }

    /// One sweeper pass: time out pending requests past
    /// their deadline, audit approved-grant expiries (once
    /// each), and prune long-dead approved grants. Expired
    /// grants are kept for a grace hour so a denied use can
    /// still say "your approved grant expired" instead of a
    /// bare denial.
    fn sweep(&self) {
        let now = now_unix();
        for request in self.take_timed_out(now) {
            self.audit.record(
                Some(&request.principal),
                Some("grant.timeout"),
                "timeout",
                json!({
                    "request_id": request.request_id,
                    "grants": request.grant_strings(),
                    "reason": request.reason,
                }),
            );
            self.push_to_principal(
                &request.principal,
                &event(
                    "grant.decided",
                    json!({
                        "request_id": request.request_id,
                        "decision": "timeout",
                        "grants": [],
                        "expires_at": Value::Null,
                        "uses_left": Value::Null,
                    }),
                ),
            );
        }
        for entry in &self.entries {
            let mut newly_expired: Vec<ApprovedGrant> = Vec::new();
            if let Ok(mut approved) = entry.approved.lock() {
                for grant in approved.iter_mut() {
                    if grant.expired_at(now) && !grant.expiry_audited {
                        grant.expiry_audited = true;
                        newly_expired.push(grant.clone());
                    }
                }
                approved.retain(|grant| {
                    grant.uses_left != Some(0)
                        && grant
                            .expires_at
                            .is_none_or(|expiry| now < expiry.saturating_add(3600))
                });
            }
            for grant in newly_expired {
                self.audit.record(
                    Some(&entry.principal()),
                    Some("grant.expired"),
                    "expired",
                    json!({
                        "grant": grant.grant.as_str(),
                        "request_id": grant.request_id,
                        "approved_by": grant.approved_by,
                    }),
                );
            }
        }
    }

    /// Remove and return pending requests past deadline.
    fn take_timed_out(&self, now: i64) -> Vec<PendingRequest> {
        let Ok(mut pending) = self.pending.lock() else {
            return Vec::new();
        };
        let timed_out: Vec<String> = pending
            .values()
            .filter(|request| now >= request.deadline)
            .map(|request| request.request_id.clone())
            .collect();
        timed_out
            .into_iter()
            .filter_map(|id| pending.remove(&id))
            .collect()
    }
}

/// Bind the Unix socket, removing a stale socket file first. If
/// something is already listening on the path, that is a clean
/// startup error, not a silent takeover.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    if path.exists() {
        match UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("{} is already served by a running daemon", path.display()),
                ));
            }
            Err(_) => {
                // Stale socket file from a dead daemon.
                std::fs::remove_file(path)?;
            }
        }
    }
    UnixListener::bind(path)
}

/// Serve forever: build the registry, accept, spawn a thread
/// per connection.
pub fn serve(listener: UnixListener, auth: Arc<Auth>) -> io::Result<()> {
    let auth = Arc::try_unwrap(auth).unwrap_or_else(|arc| Auth {
        config: ParsedConfig {
            identities: arc.config.identities.clone(),
        },
        dev_token: arc.dev_token.clone(),
        audit_log: arc.audit_log.clone(),
        state_file: arc.state_file.clone(),
        grant_pending_timeout_secs: arc.grant_pending_timeout_secs,
        grant_rerequest_rate_limit_secs: arc.grant_rerequest_rate_limit_secs,
    });
    let daemon = Arc::new(Daemon::new(auth)?);
    // Approval sweeper: pending-request timeouts and
    // approved-grant expiry, made visible (event + audit)
    // even if nobody asks again.
    {
        let daemon = Arc::clone(&daemon);
        thread::spawn(move || loop {
            thread::sleep(Duration::from_millis(100));
            daemon.sweep();
        });
    }
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let daemon = Arc::clone(&daemon);
                thread::spawn(move || handle_connection(stream, &daemon));
            }
            Err(e) => {
                eprintln!("[rust-services] accept failed: {e}");
            }
        }
    }
    Ok(())
}

fn send(writer: &Writer, msg: &Value) {
    if let Ok(mut stream) = writer.lock() {
        let _ = writeln!(stream, "{msg}");
        let _ = stream.flush();
    }
}

/// Read one NDJSON line with a hard cap. `Ok(None)` is a clean
/// EOF. An oversize line is an error without allocating past the
/// cap.
fn read_line_capped(reader: &mut impl BufRead, cap: usize) -> io::Result<Option<String>> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            // EOF: a partial line with no newline is still a line.
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > cap {
                return Err(oversize());
            }
            buf.extend_from_slice(&chunk[..pos]);
            reader.consume(pos + 1);
            break;
        }
        if buf.len() + chunk.len() > cap {
            return Err(oversize());
        }
        let len = chunk.len();
        buf.extend_from_slice(chunk);
        reader.consume(len);
    }
    // Lossy is fine: invalid UTF-8 becomes replacement chars and
    // the JSON parse rejects it as garbage, not a crash.
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn oversize() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("line exceeds the {MAX_LINE_BYTES}-byte cap"),
    )
}

fn handle_connection(stream: UnixStream, daemon: &Daemon) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let Ok(shutdown_half) = stream.try_clone() else {
        return;
    };
    let writer: Writer = Arc::new(Mutex::new(stream));
    let mut reader = BufReader::new(read_half);
    let processes: ProcessTable = Arc::new(Mutex::new(HashMap::new()));
    let conn_id = daemon.next_conn_id.fetch_add(1, Ordering::SeqCst);

    // --- hello -------------------------------------------------
    let entry = match read_hello(&mut reader, &writer, daemon) {
        Some(entry) => entry,
        None => return, // error already sent + audited; close
    };
    let principal = entry.principal();
    if let Ok(mut live) = entry.live.lock() {
        live.push(LiveConnection {
            id: conn_id,
            writer: Arc::clone(&writer),
            shutdown: shutdown_half,
            processes: Arc::downgrade(&processes),
        });
    }

    // --- request loop ------------------------------------------
    let mut next_handle: u64 = 1;
    loop {
        let line = match read_line_capped(&mut reader, MAX_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => break, // client went away (or revoke closed us)
            Err(_) => {
                let err = SvcError::too_large(format!(
                    "line exceeds the {MAX_LINE_BYTES}-byte cap; closing"
                ));
                daemon
                    .audit
                    .record(Some(&principal), None, err.code, json!({}));
                send(&writer, &reply_err(&Value::Null, &err));
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(msg) => msg,
            Err(_) => {
                let err = SvcError::invalid("line is not valid JSON");
                daemon
                    .audit
                    .record(Some(&principal), None, err.code, json!({}));
                send(&writer, &reply_err(&Value::Null, &err));
                continue;
            }
        };
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let method = msg.get("method").and_then(Value::as_str);
        if let Err(err) = check_version(&msg) {
            daemon
                .audit
                .record(Some(&principal), method, err.code, json!({}));
            send(&writer, &reply_err(&id, &err));
            continue;
        }
        if msg.get("type").and_then(Value::as_str) != Some("request") {
            let err = SvcError::invalid("expected a \"request\" message after hello");
            daemon
                .audit
                .record(Some(&principal), method, err.code, json!({}));
            send(&writer, &reply_err(&id, &err));
            continue;
        }
        let Some(method) = method else {
            let err = SvcError::invalid("request has no \"method\"");
            daemon
                .audit
                .record(Some(&principal), None, err.code, json!({}));
            send(&writer, &reply_err(&id, &err));
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
        let mut summary = summarize_params(method, &params);

        // Revoked (raced with identity.revoke closing us, or
        // self-revoke): visible error, then close.
        if entry.revoked.load(Ordering::SeqCst) {
            let err = SvcError::revoked(format!("principal {principal} has been revoked; closing"));
            daemon
                .audit
                .record(Some(&principal), Some(method), err.code, summary);
            send(&writer, &reply_err(&id, &err));
            break;
        }
        // Expired mid-session: visible denial, connection
        // stays open so the agent sees why (AGENTIC.md §3.6).
        if entry.identity.expired_at(now_unix()) {
            let err = SvcError::expired(format!(
                "principal {principal} expired at {}; request a new grant",
                entry.identity.expires_at.unwrap_or(0)
            ));
            daemon
                .audit
                .record(Some(&principal), Some(method), err.code, summary);
            send(&writer, &reply_err(&id, &err));
            continue;
        }

        let mut ctx = Ctx {
            daemon,
            entry: &entry,
            conn_id,
            writer: &writer,
            processes: &processes,
            next_handle: &mut next_handle,
            consumed_grant: None,
        };
        let outcome = dispatch(&mut ctx, method, &params);
        if let Some(consumed) = &ctx.consumed_grant {
            // A once-grant spent by this request is part of
            // the audit record of the act it authorized.
            if let Value::Object(fields) = &mut summary {
                fields.insert("grant_consumed".to_string(), json!(consumed));
            }
        }
        match outcome {
            Ok(result) => {
                daemon
                    .audit
                    .record(Some(&principal), Some(method), "ok", summary);
                send(&writer, &reply_ok(&id, result));
            }
            Err(err) => {
                daemon
                    .audit
                    .record(Some(&principal), Some(method), err.code, summary);
                send(&writer, &reply_err(&id, &err));
            }
        }
    }

    // Disconnect (or revoke): kill this connection's processes
    // and deregister from the principal.
    kill_table_processes(&processes);
    if let Ok(mut live) = entry.live.lock() {
        live.retain(|conn| conn.id != conn_id);
    };
}

/// Kill every process in a connection's table; returns how
/// many were killed. Closing input/master clones too: a PTY
/// child that somehow survives SIGKILL still sees its master
/// go.
fn kill_table_processes(processes: &ProcessTable) -> usize {
    let pids: Vec<u32> = processes
        .lock()
        .map(|mut map| {
            let pids: Vec<u32> = map.values().map(|entry| entry.pid).collect();
            map.clear();
            pids
        })
        .unwrap_or_default();
    for pid in &pids {
        kill_pid(*pid);
    }
    pids.len()
}

/// Read and validate the hello. On any failure, send one error
/// reply, audit it, and return None (caller closes).
fn read_hello(
    reader: &mut impl BufRead,
    writer: &Writer,
    daemon: &Daemon,
) -> Option<Arc<PrincipalEntry>> {
    let fail = |principal: Option<&str>, method: Option<&str>, err: SvcError| {
        daemon.audit.record(principal, method, err.code, json!({}));
        send(writer, &reply_err(&Value::Null, &err));
        None
    };
    let line = match read_line_capped(reader, MAX_LINE_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) => return None, // connected and left; nothing to say
        Err(_) => {
            return fail(
                None,
                None,
                SvcError::too_large(format!(
                    "line exceeds the {MAX_LINE_BYTES}-byte cap; closing"
                )),
            )
        }
    };
    let msg: Value = match serde_json::from_str(&line) {
        Ok(msg) => msg,
        Err(_) => {
            return fail(
                None,
                None,
                SvcError::invalid("first message is not valid JSON"),
            )
        }
    };
    let method = msg.get("method").and_then(Value::as_str);
    if let Err(err) = check_version(&msg) {
        return fail(None, method, err);
    }
    if msg.get("type").and_then(Value::as_str) != Some("hello") {
        return fail(
            None,
            method,
            SvcError::invalid("first message must be a hello with a token"),
        );
    }
    let Some(token) = msg.get("token").and_then(Value::as_str) else {
        return fail(
            None,
            Some("hello"),
            SvcError::invalid("hello has no \"token\""),
        );
    };
    let Some(entry) = daemon.lookup(token) else {
        return fail(None, Some("hello"), SvcError::denied("unknown token"));
    };
    let principal = entry.principal();
    if entry.revoked.load(Ordering::SeqCst) {
        return fail(
            Some(&principal),
            Some("hello"),
            SvcError::revoked(format!("principal {principal} has been revoked")),
        );
    }
    if entry.identity.expired_at(now_unix()) {
        return fail(
            Some(&principal),
            Some("hello"),
            SvcError::expired(format!(
                "principal {principal} expired at {}; request a new grant",
                entry.identity.expires_at.unwrap_or(0)
            )),
        );
    }
    daemon
        .audit
        .record(Some(&principal), Some("hello"), "ok", json!({}));
    send(
        writer,
        &reply_ok(
            &Value::Null,
            json!({
                "principal": principal,
                "kind": entry.identity.kind.as_str(),
                // Effective scope: config + live approved
                // grants, so a reconnecting agent sees the
                // badge it actually holds.
                "capabilities": entry.effective_caps(now_unix()).grant_strings(),
                "expires_at": entry.identity.expires_at,
            }),
        ),
    );
    Some(entry)
}

/// Everything a method handler may need.
struct Ctx<'a> {
    daemon: &'a Daemon,
    entry: &'a PrincipalEntry,
    conn_id: u64,
    writer: &'a Writer,
    processes: &'a ProcessTable,
    next_handle: &'a mut u64,
    /// Set by dispatch when this request consumed a
    /// once-grant; merged into the audit summary.
    consumed_grant: Option<String>,
}

impl Ctx<'_> {
    /// Config grants only (no approved grants).
    fn config_caps(&self) -> &Capabilities {
        &self.entry.identity.caps
    }

    /// Effective grants, read live from the registry:
    /// config + unexpired approved grants. This is what
    /// handlers check, so approvals land on existing
    /// connections with no reconnect.
    fn caps(&self) -> Capabilities {
        self.entry.effective_caps(now_unix())
    }
}

/// One dispatchable method. The table is the single source
/// for both dispatch and `services.describe`, so the
/// catalogue an agent discovers cannot drift from what the
/// daemon actually does.
struct MethodSpec {
    name: &'static str,
    /// Grants, any one of which allows the method. Empty =
    /// any authenticated principal (services.describe only).
    grants_any_of: &'static [&'static str],
    params: &'static [ParamSpec],
    description: &'static str,
    handler: Handler,
}

struct ParamSpec {
    name: &'static str,
    ty: &'static str,
    required: bool,
    description: &'static str,
}

#[derive(Clone, Copy)]
enum Handler {
    SystemInfo,
    FilesList,
    FilesRead,
    FilesWrite,
    FilesStat,
    ProcessList,
    ProcessRun,
    ProcessInput,
    ProcessResize,
    ProcessKill,
    SeatInfo,
    IdentityList,
    IdentityRevoke,
    AuditList,
    Describe,
    GrantRequest,
    GrantPending,
    GrantDecide,
    GrantList,
    GrantRevoke,
}

const fn param(
    name: &'static str,
    ty: &'static str,
    required: bool,
    description: &'static str,
) -> ParamSpec {
    ParamSpec {
        name,
        ty,
        required,
        description,
    }
}

const METHODS: &[MethodSpec] = &[
    MethodSpec {
        name: "system.info",
        grants_any_of: &["system:read"],
        params: &[],
        description: "Hostname, kernel, uptime, memory, CPU count from /proc.",
        handler: Handler::SystemInfo,
    },
    MethodSpec {
        name: "files.list",
        grants_any_of: &["files:read:<root>"],
        params: &[param("path", "string", true, "Absolute path under a granted root.")],
        description: "List a directory, entries sorted by name.",
        handler: Handler::FilesList,
    },
    MethodSpec {
        name: "files.read",
        grants_any_of: &["files:read:<root>"],
        params: &[
            param("path", "string", true, "Absolute path under a granted root."),
            param("max_bytes", "integer", false, "Read cap; default 256 KiB, ceiling 4 MiB."),
        ],
        description: "Read a file as base64, with size and truncated flag.",
        handler: Handler::FilesRead,
    },
    MethodSpec {
        name: "files.write",
        grants_any_of: &["files:write:<root>"],
        params: &[
            param("path", "string", true, "Absolute path under a granted root; parent must exist."),
            param("data_base64", "string", true, "File contents, base64; cap 4 MiB decoded."),
        ],
        description: "Create or truncate a file.",
        handler: Handler::FilesWrite,
    },
    MethodSpec {
        name: "files.stat",
        grants_any_of: &["files:read:<root>"],
        params: &[param("path", "string", true, "Absolute path under a granted root.")],
        description: "Kind, size, modified time, readonly flag.",
        handler: Handler::FilesStat,
    },
    MethodSpec {
        name: "process.list",
        grants_any_of: &["process:list"],
        params: &[],
        description: "pid, name, state, ppid for every process, from /proc.",
        handler: Handler::ProcessList,
    },
    MethodSpec {
        name: "process.run",
        grants_any_of: &["process:run"],
        params: &[
            param("argv", "string[]", true, "Command and arguments, exec'd directly, never a shell."),
            param("cwd", "string", false, "Working directory."),
            param("stdin", "boolean", false, "Open a stdin pipe for process.input (pipe mode)."),
            param("pty", "boolean", false, "Run under a PTY: session leader, merged output."),
            param("cols", "integer", false, "PTY columns 1-1000, default 80 (pty only)."),
            param("rows", "integer", false, "PTY rows 1-1000, default 24 (pty only)."),
        ],
        description: "Run a process; output streams as process.output events, then process.exit. Max 8 per connection; disconnect or revoke kills them.",
        handler: Handler::ProcessRun,
    },
    MethodSpec {
        name: "process.input",
        grants_any_of: &["process:run"],
        params: &[
            param("handle", "integer", true, "Handle from process.run on this connection."),
            param("data_base64", "string", false, "Bytes to write, base64; cap 256 KiB. Optional only with eof:true."),
            param("eof", "boolean", false, "Close stdin after writing: pipe-mode child reads EOF. One-way; later input is invalid."),
        ],
        description: "Write to a process's stdin pipe or PTY master; eof:true half-closes stdin after the write.",
        handler: Handler::ProcessInput,
    },
    MethodSpec {
        name: "process.resize",
        grants_any_of: &["process:run"],
        params: &[
            param("handle", "integer", true, "Handle from process.run on this connection."),
            param("cols", "integer", true, "New PTY columns 1-1000."),
            param("rows", "integer", true, "New PTY rows 1-1000."),
        ],
        description: "Resize a PTY process (TIOCSWINSZ + SIGWINCH).",
        handler: Handler::ProcessResize,
    },
    MethodSpec {
        name: "process.kill",
        grants_any_of: &["process:run"],
        params: &[param("handle", "integer", true, "Handle from process.run on this connection.")],
        description: "SIGKILL a process; process.exit still reports (code null).",
        handler: Handler::ProcessKill,
    },
    MethodSpec {
        name: "seat.info",
        grants_any_of: &["seat:read"],
        params: &[],
        description: "Honest seat snapshot: DRM cards/connectors, input devices.",
        handler: Handler::SeatInfo,
    },
    MethodSpec {
        name: "identity.list",
        grants_any_of: &["agent:approve"],
        params: &[],
        description: "Every principal: kind, capabilities, expiry, revoked state, live connections. Never tokens.",
        handler: Handler::IdentityList,
    },
    MethodSpec {
        name: "identity.revoke",
        grants_any_of: &["agent:approve"],
        params: &[param("principal", "string", true, "Principal to revoke, e.g. agent:hello-nurse.")],
        description: "Revoke a principal immediately: live connections get a revoked error and close, spawned processes are killed, approved grants are dropped. Persists across restarts when a state file is configured.",
        handler: Handler::IdentityRevoke,
    },
    MethodSpec {
        name: "audit.list",
        grants_any_of: &["audit:read", "audit:read:all"],
        params: &[
            param("limit", "integer", false, "Max entries; default 100, ceiling 1000."),
            param("since_seq", "integer", false, "Only entries after this seq (polling)."),
        ],
        description: "Audit entries, oldest first. audit:read sees own entries; audit:read:all sees everyone's. Hash-chained; denials included.",
        handler: Handler::AuditList,
    },
    MethodSpec {
        name: "grant.request",
        grants_any_of: &[],
        params: &[
            param("grants", "string[]", true, "Grant strings being requested, e.g. [\"process:run\"]."),
            param("reason", "string", true, "Why, in plain words, for the approval card. Agent-supplied text."),
            param("ttl_secs", "integer|string", false, "\"once\", seconds, or null/absent for session. The approver may narrow, never widen."),
        ],
        description: "Ask for grants you do not hold. Non-blocking: replies {request_id, status:\"pending\"} immediately and pushes grant.requested to agent:approve holders; the outcome arrives as a grant.decided event. Standing denial (\"never\") auto-denies identical re-requests; re-asking after a plain denial is rate-limited (error code rate_limited).",
        handler: Handler::GrantRequest,
    },
    MethodSpec {
        name: "grant.pending",
        grants_any_of: &["agent:approve"],
        params: &[],
        description: "Open grant requests awaiting a decision, oldest first.",
        handler: Handler::GrantPending,
    },
    MethodSpec {
        name: "grant.decide",
        grants_any_of: &["agent:approve"],
        params: &[
            param("request_id", "string", true, "Request to decide, from grant.requested / grant.pending."),
            param("decision", "string", true, "\"approve\", \"deny\", or \"never\" (standing denial)."),
            param("grants", "string[]", false, "Approve only: narrowed subset of the requested grants (file roots prefix-confined). Defaults to everything requested."),
            param("ttl_secs", "integer|string", false, "Approve only: \"once\", seconds, or null/absent. Narrowed against the requested duration; omitted means as requested."),
        ],
        description: "Decide a grant request. Self-approval is refused even with agent:approve. Approved grants live immediately on the requester's existing connections; the requester is pushed grant.decided.",
        handler: Handler::GrantDecide,
    },
    MethodSpec {
        name: "grant.list",
        grants_any_of: &[],
        params: &[param("principal", "string", false, "Whose grants; default your own. Another principal needs agent:approve.")],
        description: "Live grants with source (config|approved), expires_at, and uses_left. Approved grants are session-scoped and never persisted.",
        handler: Handler::GrantList,
    },
    MethodSpec {
        name: "grant.revoke",
        grants_any_of: &["agent:approve"],
        params: &[
            param("principal", "string", true, "Principal holding the approved grant."),
            param("grant", "string", true, "Approved grant string to remove early."),
        ],
        description: "Remove one approved grant before it expires. Config grants are not removable this way; identity.revoke is the hammer for those.",
        handler: Handler::GrantRevoke,
    },
    MethodSpec {
        name: "services.describe",
        grants_any_of: &[],
        params: &[],
        description: "This catalogue: methods, grants, events, error codes. No grant needed beyond hello, so agents can discover the API.",
        handler: Handler::Describe,
    },
];

/// Would `caps` authorize this method call? Mirrors the
/// grant check each handler performs, so dispatch can tell
/// whether an approved (possibly once-only) grant is what
/// lets a request through. File methods check confinement
/// of the actual path; malformed params authorize nothing
/// (the handler then reports them invalid, and no
/// once-grant is spent on a malformed call).
fn authorized(caps: &Capabilities, handler: Handler, params: &Value, own_principal: &str) -> bool {
    match handler {
        Handler::SystemInfo => caps.system_read(),
        Handler::FilesList | Handler::FilesRead | Handler::FilesStat => params
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| caps.confine_read(path).is_ok()),
        Handler::FilesWrite => params
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| caps.confine_write(path).is_ok()),
        Handler::ProcessList => caps.process_list(),
        Handler::ProcessRun
        | Handler::ProcessInput
        | Handler::ProcessResize
        | Handler::ProcessKill => caps.process_run(),
        Handler::SeatInfo => caps.seat_read(),
        Handler::IdentityList
        | Handler::IdentityRevoke
        | Handler::GrantPending
        | Handler::GrantDecide
        | Handler::GrantRevoke => caps.agent_approve(),
        Handler::AuditList => caps.audit_read(),
        Handler::GrantList => match params.get("principal").and_then(Value::as_str) {
            None => true,
            Some(principal) => principal == own_principal || caps.agent_approve(),
        },
        // Discovery and asking need no grant beyond hello.
        Handler::Describe | Handler::GrantRequest => true,
    }
}

/// The grant kind a method needs, for matching an approved
/// grant against a request (once-consumption and the
/// expired-grant message). File grants match by root
/// coverage of the resolved path instead; see
/// `consume_once_grant`.
fn required_grant(handler: Handler) -> Option<Grant> {
    match handler {
        Handler::SystemInfo => Some(Grant::SystemRead),
        Handler::ProcessList => Some(Grant::ProcessList),
        Handler::ProcessRun
        | Handler::ProcessInput
        | Handler::ProcessResize
        | Handler::ProcessKill => Some(Grant::ProcessRun),
        Handler::SeatInfo => Some(Grant::SeatRead),
        Handler::IdentityList
        | Handler::IdentityRevoke
        | Handler::GrantPending
        | Handler::GrantDecide
        | Handler::GrantRevoke => Some(Grant::AgentApprove),
        Handler::AuditList => Some(Grant::AuditRead),
        _ => None,
    }
}

fn dispatch(ctx: &mut Ctx, method: &str, params: &Value) -> Result<Value, SvcError> {
    let Some(spec) = METHODS.iter().find(|spec| spec.name == method) else {
        return Err(SvcError::invalid(format!("unknown method {method:?}")));
    };
    let now = now_unix();
    let caps = ctx.caps();
    let own = ctx.entry.principal();
    if !authorized(ctx.config_caps(), spec.handler, params, &own)
        && authorized(&caps, spec.handler, params, &own)
    {
        // Config grants alone would deny; a live approved
        // grant is what lets this through. Spend a use if
        // that grant is once-only.
        ctx.consumed_grant = consume_once_grant(ctx.entry, spec.handler, params, now);
    } else if !authorized(&caps, spec.handler, params, &own) {
        // Visible expiry: if an expired approved grant is
        // the difference, say so and name the re-request
        // path instead of a bare denial (AGENTIC.md §3.6).
        if let Some(expired) = expired_covering_grant(ctx.entry, spec.handler, params, now) {
            return Err(SvcError::denied(format!(
                "approved grant {expired} has expired; \
                 use grant.request to ask again"
            )));
        }
    }
    let caps = &caps;
    match spec.handler {
        Handler::SystemInfo => services::system_info(caps),
        Handler::FilesList => services::files_list(caps, params),
        Handler::FilesRead => services::files_read(caps, params),
        Handler::FilesWrite => services::files_write(caps, params),
        Handler::FilesStat => services::files_stat(caps, params),
        Handler::ProcessList => services::process_list(caps),
        Handler::SeatInfo => services::seat_info(caps),
        Handler::ProcessRun => {
            process_run(caps, params, ctx.writer, ctx.processes, ctx.next_handle)
        }
        Handler::ProcessInput => process_input(caps, params, ctx.processes),
        Handler::ProcessResize => process_resize(caps, params, ctx.processes),
        Handler::ProcessKill => process_kill(caps, params, ctx.processes),
        Handler::IdentityList => identity_list(ctx),
        Handler::IdentityRevoke => identity_revoke(ctx, params),
        Handler::AuditList => audit_list(ctx, params),
        Handler::Describe => Ok(describe()),
        Handler::GrantRequest => grant_request(ctx, params),
        Handler::GrantPending => grant_pending(ctx),
        Handler::GrantDecide => grant_decide(ctx, params),
        Handler::GrantList => grant_list(ctx, params),
        Handler::GrantRevoke => grant_revoke(ctx, params),
    }
}

/// Does this approved grant match what the method needs?
/// Simple grants match by kind (audit:read:all also covers
/// audit.list); file grants match when their root covers
/// the path the effective caps resolved.
fn approved_matches(
    approved: &ApprovedGrant,
    handler: Handler,
    params: &Value,
    effective: &Capabilities,
) -> bool {
    match handler {
        Handler::FilesList | Handler::FilesRead | Handler::FilesStat => {
            let Grant::FilesRead(root) = &approved.grant else {
                return false;
            };
            params
                .get("path")
                .and_then(Value::as_str)
                .and_then(|path| effective.confine_read(path).ok())
                .is_some_and(|resolved| {
                    root.canonicalize()
                        .is_ok_and(|root| resolved.starts_with(&root))
                })
        }
        Handler::FilesWrite => {
            let Grant::FilesWrite(root) = &approved.grant else {
                return false;
            };
            params
                .get("path")
                .and_then(Value::as_str)
                .and_then(|path| effective.confine_write(path).ok())
                .is_some_and(|resolved| {
                    root.canonicalize()
                        .is_ok_and(|root| resolved.starts_with(&root))
                })
        }
        Handler::AuditList => {
            matches!(approved.grant, Grant::AuditRead | Grant::AuditReadAll)
        }
        Handler::GrantList => approved.grant == Grant::AgentApprove,
        _ => required_grant(handler).is_some_and(|required| approved.grant == required),
    }
}

/// Spend one use of a once-grant that authorized this
/// request. Called only when config grants alone would
/// deny and effective grants allow, so a once-grant is
/// never spent on something the principal could already
/// do. Returns the grant string spent, for the audit
/// summary. Consumption happens at authorization time: a
/// request the grant lets through counts as its use even
/// if the handler then fails for another reason.
fn consume_once_grant(
    entry: &PrincipalEntry,
    handler: Handler,
    params: &Value,
    now: i64,
) -> Option<String> {
    let effective = entry.effective_caps(now);
    let Ok(mut approved) = entry.approved.lock() else {
        return None;
    };
    // Prefer the grant expiring soonest among once-grants
    // that match, so none lingers past its moment.
    let candidate = approved
        .iter()
        .enumerate()
        .filter(|(_, grant)| {
            grant.live_at(now)
                && grant.uses_left.is_some()
                && approved_matches(grant, handler, params, &effective)
        })
        .min_by_key(|(_, grant)| grant.expires_at.unwrap_or(i64::MAX))
        .map(|(index, _)| index)?;
    let grant = &mut approved[candidate];
    let spent = grant.grant.as_str();
    if let Some(uses) = grant.uses_left.as_mut() {
        *uses = uses.saturating_sub(1);
    }
    if grant.uses_left == Some(0) {
        approved.remove(candidate);
    }
    Some(spent)
}

/// An expired approved grant that would have authorized
/// this request, for the visible-expiry denial message.
fn expired_covering_grant(
    entry: &PrincipalEntry,
    handler: Handler,
    params: &Value,
    now: i64,
) -> Option<String> {
    let approved = entry.approved.lock().ok()?;
    let expired: Vec<ApprovedGrant> = approved
        .iter()
        .filter(|grant| grant.expired_at(now) && grant.uses_left != Some(0))
        .cloned()
        .collect();
    if expired.is_empty() {
        return None;
    }
    let with_expired = entry.identity.caps.extended(
        &expired
            .iter()
            .map(|grant| grant.grant.clone())
            .collect::<Vec<_>>(),
    );
    if !authorized(&with_expired, handler, params, &entry.principal()) {
        return None;
    }
    expired
        .iter()
        .find(|grant| approved_matches(grant, handler, params, &with_expired))
        .map(|grant| grant.grant.as_str())
}

/// `identity.list` — the registry, for the approval
/// authority. Tokens never appear.
fn identity_list(ctx: &Ctx) -> Result<Value, SvcError> {
    if !ctx.caps().agent_approve() {
        return Err(SvcError::denied(
            "identity.list needs the agent:approve grant",
        ));
    }
    let now = now_unix();
    let principals: Vec<Value> = ctx
        .daemon
        .entries
        .iter()
        .map(|entry| {
            json!({
                "principal": entry.principal(),
                "kind": entry.identity.kind.as_str(),
                "capabilities": entry.effective_caps(now).grant_strings(),
                "approved_grants": entry.live_approved(now).iter()
                    .map(|approved| approved.grant.as_str()).collect::<Vec<_>>(),
                "expires_at": entry.identity.expires_at,
                "expired": entry.identity.expired_at(now),
                "revoked": entry.revoked.load(Ordering::SeqCst),
                "live_connections": entry.live_count(),
            })
        })
        .collect();
    Ok(json!({"principals": principals}))
}

/// `identity.revoke {principal}` — one-tap revoke
/// (AGENTIC.md §3.6): the registry entry dies, live
/// connections get a `revoked` error and close, spawned
/// processes are killed, approved grants are dropped.
/// Idempotent. The caller's own connection is not closed
/// mid-reply if it revokes itself; its next request gets
/// the `revoked` error and closes. With a state file the
/// revocation persists across restarts; without one it is
/// runtime-only and a restart un-revokes.
fn identity_revoke(ctx: &Ctx, params: &Value) -> Result<Value, SvcError> {
    if !ctx.caps().agent_approve() {
        return Err(SvcError::denied(
            "identity.revoke needs the agent:approve grant",
        ));
    }
    let target = params
        .get("principal")
        .and_then(Value::as_str)
        .ok_or_else(|| SvcError::invalid("identity.revoke needs a \"principal\""))?;
    let Some(entry) = ctx.daemon.by_principal(target) else {
        return Err(SvcError::not_found(format!(
            "no principal {target:?} in the registry"
        )));
    };
    let already_revoked = entry.revoked.swap(true, Ordering::SeqCst);
    if !already_revoked {
        ctx.daemon.state.record_identity_revoke(&entry.principal());
    }
    if let Ok(mut approved) = entry.approved.lock() {
        approved.clear();
    }
    let live: Vec<LiveConnection> = entry
        .live
        .lock()
        .map(|mut live| std::mem::take(&mut *live))
        .unwrap_or_default();
    let mut connections_closed = 0;
    let mut processes_killed = 0;
    for conn in live {
        if let Some(processes) = conn.processes.upgrade() {
            processes_killed += kill_table_processes(&processes);
        }
        if conn.id == ctx.conn_id {
            // Self-revoke: keep the connection for this reply;
            // the request loop closes it on the next request.
            if let Ok(mut live) = entry.live.lock() {
                live.push(conn);
            }
            continue;
        }
        send(
            &conn.writer,
            &reply_err(
                &Value::Null,
                &SvcError::revoked(format!(
                    "principal {} has been revoked; closing",
                    entry.principal()
                )),
            ),
        );
        let _ = conn.shutdown.shutdown(Shutdown::Both);
        connections_closed += 1;
    }
    Ok(json!({
        "principal": entry.principal(),
        "revoked": true,
        "already_revoked": already_revoked,
        "connections_closed": connections_closed,
        "processes_killed": processes_killed,
    }))
}

/// `audit.list {limit?, since_seq?}` — own entries with
/// `audit:read`, everyone's with `audit:read:all`.
fn audit_list(ctx: &Ctx, params: &Value) -> Result<Value, SvcError> {
    let caps = ctx.caps();
    let only_principal = if caps.audit_read_all() {
        None
    } else if caps.audit_read() {
        Some(ctx.entry.principal())
    } else {
        return Err(SvcError::denied(
            "audit.list needs the audit:read or audit:read:all grant",
        ));
    };
    let limit = match params.get("limit") {
        None => 100,
        Some(value) => {
            let limit = value
                .as_u64()
                .ok_or_else(|| SvcError::invalid("limit must be a positive integer"))?;
            if limit == 0 {
                return Err(SvcError::invalid("limit must be a positive integer"));
            }
            limit.min(1000) as usize
        }
    };
    let since_seq = match params.get("since_seq") {
        None => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| SvcError::invalid("since_seq must be an integer"))?,
        ),
    };
    let mut result = ctx
        .daemon
        .audit
        .list(limit, since_seq, only_principal.as_deref());
    // State-file append failures ride along with audit
    // drops: holes in either record are visible, never
    // silent.
    result["state_write_dropped"] = json!(ctx.daemon.state.dropped());
    Ok(result)
}

/// Parse a `grants` param: non-empty array of grant
/// strings, deduplicated, each validated. Unknown grants
/// are invalid here just as in config — never silently
/// dropped or widened.
fn parse_grants_param(params: &Value, method: &str) -> Result<Vec<Grant>, SvcError> {
    let items = params
        .get("grants")
        .and_then(Value::as_array)
        .ok_or_else(|| SvcError::invalid(format!("{method} needs a \"grants\" array")))?;
    if items.is_empty() {
        return Err(SvcError::invalid(format!(
            "{method} \"grants\" must not be empty"
        )));
    }
    if items.len() > 32 {
        return Err(SvcError::invalid(format!(
            "{method} \"grants\" is capped at 32 entries"
        )));
    }
    let mut grants: Vec<Grant> = Vec::new();
    for item in items {
        let text = item
            .as_str()
            .ok_or_else(|| SvcError::invalid("grant entries must be strings"))?;
        let grant = Grant::parse(text).map_err(SvcError::invalid)?;
        if !grants.contains(&grant) {
            grants.push(grant);
        }
    }
    Ok(grants)
}

/// `grant.request {grants, reason, ttl_secs?}` — ask for
/// grants not held (AGENTIC.md §3.5). Non-blocking: the
/// reply is immediate, approvers are pushed
/// `grant.requested`, and the outcome arrives later as
/// `grant.decided`. A standing denial ("never") auto-denies
/// an identical re-request immediately; a plain denial
/// rate-limits identical re-asks.
fn grant_request(ctx: &Ctx, params: &Value) -> Result<Value, SvcError> {
    let grants = parse_grants_param(params, "grant.request")?;
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.trim().is_empty())
        .ok_or_else(|| {
            SvcError::invalid("grant.request needs a non-empty \"reason\" for the approval card")
        })?;
    if reason.len() > 2048 {
        return Err(SvcError::invalid(
            "grant.request \"reason\" is capped at 2048 bytes",
        ));
    }
    let ttl = Ttl::parse(params).map_err(SvcError::invalid)?;
    let principal = ctx.entry.principal();
    let key = grant_set_key(&grants);
    let now = now_unix();

    // Standing denial: identical re-request auto-denied.
    let standing = ctx
        .daemon
        .standing_denials
        .lock()
        .map(|denials| denials.contains(&(principal.clone(), key.clone())))
        .unwrap_or(false);
    if standing {
        let request_id = format!(
            "req-{}",
            ctx.daemon.next_request_id.fetch_add(1, Ordering::SeqCst)
        );
        ctx.daemon.audit.record(
            Some(&principal),
            Some("grant.never"),
            "denied",
            json!({
                "request_id": request_id,
                "grants": grants.iter().map(Grant::as_str).collect::<Vec<_>>(),
                "auto_denied": true,
            }),
        );
        // Answered in the reply itself, no grant.decided
        // event: the event would race ahead of the reply on
        // the requesting connection and clients skipping to
        // their reply would drop it.
        return Ok(json!({
            "request_id": request_id,
            "status": "denied",
            "decision": "never",
            "grants": [],
            "expires_at": Value::Null,
            "uses_left": Value::Null,
        }));
    }

    // Rate limit after a plain denial of the identical set.
    let denied_at = ctx
        .daemon
        .recent_denials
        .lock()
        .ok()
        .and_then(|denials| denials.get(&(principal.clone(), key.clone())).copied());
    if let Some(denied_at) = denied_at {
        let retry_at = denied_at.saturating_add(ctx.daemon.rerequest_rate_limit_secs as i64);
        if now < retry_at {
            return Err(SvcError::rate_limited(format!(
                "identical grant request was denied recently; \
                 re-ask after {retry_at} ({}s rate limit)",
                ctx.daemon.rerequest_rate_limit_secs
            )));
        }
    }

    // Idempotent duplicate: an identical open request
    // returns its id instead of stacking another card.
    let request = {
        let mut pending = ctx
            .daemon
            .pending
            .lock()
            .map_err(|_| SvcError::internal("grant registry poisoned"))?;
        if let Some(existing) = pending
            .values()
            .find(|request| request.principal == principal && grant_set_key(&request.grants) == key)
        {
            return Ok(json!({
                "request_id": existing.request_id,
                "status": "pending",
            }));
        }
        let open = pending
            .values()
            .filter(|request| request.principal == principal)
            .count();
        if open >= MAX_PENDING_PER_PRINCIPAL {
            return Err(SvcError::rate_limited(format!(
                "already {open} grant requests pending; wait for decisions"
            )));
        }
        let request = PendingRequest {
            request_id: format!(
                "req-{}",
                ctx.daemon.next_request_id.fetch_add(1, Ordering::SeqCst)
            ),
            principal: principal.clone(),
            grants,
            reason: reason.to_string(),
            ttl,
            requested_at: now,
            deadline: now.saturating_add(ctx.daemon.pending_timeout_secs as i64),
        };
        pending.insert(request.request_id.clone(), request.clone());
        request
    };

    ctx.daemon
        .push_to_approvers(&principal, &event("grant.requested", request.to_json()));
    Ok(json!({
        "request_id": request.request_id,
        "status": "pending",
    }))
}

/// `grant.pending` — open requests, for approvers
/// (approval cards render from this plus the pushed
/// `grant.requested` events).
fn grant_pending(ctx: &Ctx) -> Result<Value, SvcError> {
    if !ctx.caps().agent_approve() {
        return Err(SvcError::denied(
            "grant.pending needs the agent:approve grant",
        ));
    }
    // Lazy timeout so the list is never stale even between
    // sweeper passes.
    ctx.daemon.sweep();
    let mut requests: Vec<PendingRequest> = ctx
        .daemon
        .pending
        .lock()
        .map(|pending| pending.values().cloned().collect())
        .unwrap_or_default();
    requests.sort_by(|a, b| {
        a.requested_at
            .cmp(&b.requested_at)
            .then(a.request_id.cmp(&b.request_id))
    });
    Ok(json!({
        "requests": requests.iter().map(PendingRequest::to_json).collect::<Vec<_>>(),
    }))
}

/// `grant.decide {request_id, decision, grants?, ttl_secs?}`
/// — the approval authority's answer. Attenuation is
/// enforced here: approved grants ⊆ requested (roots
/// prefix-confined), approved duration ≤ requested.
/// Self-approval is refused even when the requester holds
/// `agent:approve`.
fn grant_decide(ctx: &Ctx, params: &Value) -> Result<Value, SvcError> {
    if !ctx.caps().agent_approve() {
        return Err(SvcError::denied(
            "grant.decide needs the agent:approve grant",
        ));
    }
    let request_id = params
        .get("request_id")
        .and_then(Value::as_str)
        .ok_or_else(|| SvcError::invalid("grant.decide needs a \"request_id\""))?;
    let decision = params
        .get("decision")
        .and_then(Value::as_str)
        .ok_or_else(|| SvcError::invalid("grant.decide needs a \"decision\""))?;
    if !matches!(decision, "approve" | "deny" | "never") {
        return Err(SvcError::invalid(
            "decision must be \"approve\", \"deny\", or \"never\"",
        ));
    }
    // A request past its deadline has already timed out;
    // deciding it now would resurrect it.
    ctx.daemon.sweep();
    let request = ctx
        .daemon
        .pending
        .lock()
        .ok()
        .and_then(|pending| pending.get(request_id).cloned())
        .ok_or_else(|| SvcError::not_found(format!("no pending grant request {request_id:?}")))?;
    let decider = ctx.entry.principal();
    if request.principal == decider {
        return Err(SvcError::denied(
            "self-approval is refused: another agent:approve holder must decide",
        ));
    }

    // Validate the approval before removing the request, so
    // an invalid narrowing leaves it pending for a correct
    // decision instead of eating it.
    let (approved_grants, effective_ttl) = if decision == "approve" {
        let grants = match params.get("grants") {
            None => request.grants.clone(),
            Some(_) => parse_grants_param(params, "grant.decide")?,
        };
        for grant in &grants {
            if !request
                .grants
                .iter()
                .any(|requested| grant.covered_by(requested))
            {
                return Err(SvcError::invalid(format!(
                    "approved grant {} was not requested; \
                     approvals may only narrow the request",
                    grant.as_str()
                )));
            }
        }
        if ctx
            .daemon
            .by_principal(&request.principal)
            .is_some_and(|target| target.revoked.load(Ordering::SeqCst))
        {
            return Err(SvcError::invalid(format!(
                "principal {} has been revoked; cannot approve grants for it",
                request.principal
            )));
        }
        let decided_ttl = Ttl::parse(params).map_err(SvcError::invalid)?;
        // Omitted ttl means "as requested"; an explicit
        // duration narrows against the request.
        let ttl = if params.get("ttl_secs").is_none()
            && params.get("once").is_none()
            && params.get("ttl").is_none()
        {
            request.ttl
        } else {
            request.ttl.narrow(decided_ttl)
        };
        (grants, ttl)
    } else {
        (Vec::new(), Ttl::Session)
    };

    // Claim the request: if a concurrent decide or the
    // sweeper took it first, this decision loses cleanly.
    let claimed = ctx
        .daemon
        .pending
        .lock()
        .ok()
        .and_then(|mut pending| pending.remove(request_id));
    if claimed.is_none() {
        return Err(SvcError::not_found(format!(
            "no pending grant request {request_id:?}"
        )));
    }

    let now = now_unix();
    let (expires_at, uses_left) = effective_ttl.mint(now);
    match decision {
        "approve" => {
            let Some(target) = ctx.daemon.by_principal(&request.principal) else {
                return Err(SvcError::not_found(format!(
                    "no principal {:?} in the registry",
                    request.principal
                )));
            };
            if let Ok(mut approved) = target.approved.lock() {
                for grant in &approved_grants {
                    approved.push(ApprovedGrant {
                        grant: grant.clone(),
                        expires_at,
                        uses_left,
                        approved_by: decider.clone(),
                        approved_at: now,
                        request_id: request.request_id.clone(),
                        expiry_audited: false,
                    });
                }
            }
            // A fresh human approval supersedes any earlier
            // grant-revocation record for the same grant.
            if let Ok(mut revocations) = ctx.daemon.grant_revocations.lock() {
                revocations.retain(|(principal, grant)| {
                    !(principal == &request.principal
                        && approved_grants.iter().any(|g| g.as_str() == *grant))
                });
            }
        }
        "deny" => {
            if let Ok(mut denials) = ctx.daemon.recent_denials.lock() {
                denials.insert(
                    (request.principal.clone(), grant_set_key(&request.grants)),
                    now,
                );
            }
        }
        "never" => {
            if let Ok(mut denials) = ctx.daemon.standing_denials.lock() {
                denials.insert((request.principal.clone(), grant_set_key(&request.grants)));
            }
            ctx.daemon
                .state
                .record_standing_denial(&request.principal, &request.grants);
        }
        _ => unreachable!("decision validated above"),
    }

    let decided = json!({
        "request_id": request.request_id,
        "decision": decision,
        "grants": approved_grants.iter().map(Grant::as_str).collect::<Vec<_>>(),
        "expires_at": if decision == "approve" { json!(expires_at) } else { Value::Null },
        "uses_left": if decision == "approve" { json!(uses_left) } else { Value::Null },
    });
    ctx.daemon
        .push_to_principal(&request.principal, &event("grant.decided", decided.clone()));
    let mut reply = decided;
    reply["principal"] = json!(request.principal);
    Ok(reply)
}

/// `grant.list {principal?}` — live grants with source,
/// expiry, and uses left: the Settings → Agents data.
/// Own grants need no approval authority; anyone else's do.
fn grant_list(ctx: &Ctx, params: &Value) -> Result<Value, SvcError> {
    let own = ctx.entry.principal();
    let principal = match params.get("principal") {
        None => own.clone(),
        Some(value) => value
            .as_str()
            .ok_or_else(|| SvcError::invalid("principal must be a string"))?
            .to_string(),
    };
    if principal != own && !ctx.caps().agent_approve() {
        return Err(SvcError::denied(
            "listing another principal's grants needs the agent:approve grant",
        ));
    }
    let Some(entry) = ctx.daemon.by_principal(&principal) else {
        return Err(SvcError::not_found(format!(
            "no principal {principal:?} in the registry"
        )));
    };
    let now = now_unix();
    let mut grants: Vec<Value> = entry
        .identity
        .caps
        .grant_strings()
        .into_iter()
        .map(|grant| {
            json!({
                "grant": grant,
                "source": "config",
                "expires_at": entry.identity.expires_at,
                "uses_left": Value::Null,
            })
        })
        .collect();
    for approved in entry.live_approved(now) {
        grants.push(json!({
            "grant": approved.grant.as_str(),
            "source": "approved",
            "expires_at": approved.expires_at,
            "uses_left": approved.uses_left,
            "approved_by": approved.approved_by,
            "approved_at": approved.approved_at,
            "request_id": approved.request_id,
        }));
    }
    let revoked_grants: Vec<String> = ctx
        .daemon
        .grant_revocations
        .lock()
        .map(|revocations| {
            revocations
                .iter()
                .filter(|(who, _)| who == &principal)
                .map(|(_, grant)| grant.clone())
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "principal": principal,
        "grants": grants,
        "revoked_grants": revoked_grants,
    }))
}

/// `grant.revoke {principal, grant}` — remove an approved
/// grant early. Config grants are not removable this way:
/// they are the operator's standing decision, and
/// `identity.revoke` is the hammer.
fn grant_revoke(ctx: &Ctx, params: &Value) -> Result<Value, SvcError> {
    if !ctx.caps().agent_approve() {
        return Err(SvcError::denied(
            "grant.revoke needs the agent:approve grant",
        ));
    }
    let principal = params
        .get("principal")
        .and_then(Value::as_str)
        .ok_or_else(|| SvcError::invalid("grant.revoke needs a \"principal\""))?;
    let grant_text = params
        .get("grant")
        .and_then(Value::as_str)
        .ok_or_else(|| SvcError::invalid("grant.revoke needs a \"grant\""))?;
    let grant = Grant::parse(grant_text).map_err(SvcError::invalid)?;
    let Some(entry) = ctx.daemon.by_principal(principal) else {
        return Err(SvcError::not_found(format!(
            "no principal {principal:?} in the registry"
        )));
    };
    let removed = entry
        .approved
        .lock()
        .map(|mut approved| {
            let before = approved.len();
            approved.retain(|approved| approved.grant != grant);
            before - approved.len()
        })
        .unwrap_or(0);
    if removed == 0 {
        if entry.identity.caps.contains(&grant) {
            return Err(SvcError::invalid(format!(
                "{} is a config grant for {principal}; grant.revoke only removes \
                 approved grants — use identity.revoke to cut the principal off",
                grant.as_str()
            )));
        }
        return Err(SvcError::not_found(format!(
            "{principal} holds no approved grant {}",
            grant.as_str()
        )));
    }
    if let Ok(mut revocations) = ctx.daemon.grant_revocations.lock() {
        revocations.push((principal.to_string(), grant.as_str()));
    }
    ctx.daemon.state.record_grant_revoke(principal, &grant);
    Ok(json!({
        "principal": principal,
        "grant": grant.as_str(),
        "revoked": true,
        "removed": removed,
    }))
}

/// The full grant vocabulary with plain-words meanings
/// (AGENTIC.md §3.3). Badges derive from the grant set
/// host-side; this catalogue is the source they read.
const GRANT_VOCABULARY: &[(&str, &str, &str)] = &[
    ("system:read", "Read system info (hostname, kernel, uptime, memory, CPUs).", "services"),
    ("files:read:<root>", "List, read, and stat files under <root>.", "services"),
    ("files:write:<root>", "Write files under <root>.", "services"),
    ("process:list", "List running processes.", "services"),
    ("process:run", "Run processes and type into them. Effectively run code as this user; never implied by shell grants.", "services"),
    ("seat:read", "Read the seat snapshot (display cards/connectors, input devices).", "services"),
    ("shell:read", "Read shell state snapshots and subscribe to diffs.", "host"),
    ("shell:act", "Dispatch actions to any shell component.", "host"),
    ("shell:act:<component>", "Dispatch actions to that one component only.", "host"),
    ("shell:window", "Open, focus, minimize, maximize, close, move, and resize windows.", "host"),
    ("agent:task", "Create and stop its own tasks.", "host"),
    ("agent:approve", "Approval authority: revoke principals, list the registry, approve other principals' requests. Human only, in practice.", "services and host"),
    ("audit:read", "Read its own audit entries.", "services"),
    ("audit:read:all", "Read every principal's audit entries.", "services"),
    ("net:connect:<host>", "Connect to that host (future network service).", "future"),
    ("session:handoff", "Take or relinquish the desktop session.", "host"),
];

/// `services.describe` — the self-describing catalogue.
/// Deliberately no grant beyond hello: an agent must be able
/// to discover the API it is allowed to use, and the
/// catalogue itself reveals nothing about who holds what.
fn describe() -> Value {
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "principal_kinds": ["human", "component", "agent", "task"],
        "methods": METHODS.iter().map(|spec| json!({
            "name": spec.name,
            "grants_any_of": spec.grants_any_of,
            "params": spec.params.iter().map(|param| json!({
                "name": param.name,
                "type": param.ty,
                "required": param.required,
                "description": param.description,
            })).collect::<Vec<_>>(),
            "description": spec.description,
        })).collect::<Vec<_>>(),
        "events": [
            {
                "name": "process.output",
                "description": "A chunk of process output. Stream is stdout, stderr, or pty (merged).",
                "data": {"handle": "integer", "stream": "string", "data_base64": "string"},
            },
            {
                "name": "process.exit",
                "description": "Process exited, after output drained. Code is null if killed by a signal.",
                "data": {"handle": "integer", "code": "integer|null"},
            },
            {
                "name": "grant.requested",
                "description": "A principal asked for grants. Pushed to agent:approve holders only, never to the requester. Reason is agent-supplied text.",
                "data": {"request_id": "string", "principal": "string", "grants": "string[]", "reason": "string", "ttl_secs": "integer|string|null", "requested_at": "integer", "deadline": "integer"},
            },
            {
                "name": "grant.decided",
                "description": "A grant request was decided (approve, deny, never, or timeout). Pushed to the requester's connections. Approved grants are live immediately, no reconnect.",
                "data": {"request_id": "string", "decision": "string", "grants": "string[]", "expires_at": "integer|null", "uses_left": "integer|null"},
            },
        ],
        "error_codes": [
            {"code": "denied", "description": "No grant for this, or path outside the granted roots, or unknown token at hello."},
            {"code": "expired", "description": "Principal's expires_at has passed. Mid-session the connection stays open; request a new grant."},
            {"code": "revoked", "description": "Principal was revoked. Live connections get this error and close."},
            {"code": "rate_limited", "description": "Identical grant request re-asked too soon after a denial, or too many requests pending. Wait, then ask again."},
            {"code": "not_found", "description": "No such file, process handle, or principal."},
            {"code": "invalid", "description": "Malformed message or params, unknown method, relative path."},
            {"code": "too_large", "description": "Oversize line or payload, or too many processes."},
            {"code": "internal", "description": "The system call failed."},
            {"code": "version", "description": "Missing or unsupported protocol version."},
        ],
        "grants": GRANT_VOCABULARY.iter().map(|(grant, meaning, enforced_by)| json!({
            "grant": grant,
            "meaning": meaning,
            "enforced_by": enforced_by,
        })).collect::<Vec<_>>(),
    })
}

/// `process.run {argv:[...], cwd?, stdin?, pty?, cols?, rows?}` —
/// exec argv directly, never through a shell. Output streams as
/// `process.output` events; a final `process.exit` carries the
/// exit code (null if killed by a signal).
///
/// Pipe mode (default): stdout/stderr are separate pipes and keep
/// their stream names. stdin is `/dev/null` unless `stdin:true`,
/// in which case `process.input` writes to a pipe — opt-in so
/// existing command-at-a-time clients keep EOF-on-stdin semantics
/// instead of hanging a child that reads stdin.
///
/// PTY mode (`pty:true`, cols/rows default 80x24): the child is a
/// session leader with the PTY slave as controlling terminal and
/// stdin/stdout/stderr; merged output streams with stream name
/// `"pty"`, and `process.input` / `process.resize` drive the
/// master. This is the real-shell path for the terminal component.
fn process_run(
    caps: &Capabilities,
    params: &Value,
    writer: &Writer,
    processes: &ProcessTable,
    next_handle: &mut u64,
) -> Result<Value, SvcError> {
    if !caps.process_run() {
        return Err(SvcError::denied("process.run needs the process:run grant"));
    }
    let argv: Vec<String> = params
        .get("argv")
        .and_then(Value::as_array)
        .ok_or_else(|| SvcError::invalid("process.run needs an \"argv\" array"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| SvcError::invalid("argv entries must be strings"))
        })
        .collect::<Result<_, _>>()?;
    if argv.is_empty() {
        return Err(SvcError::invalid("argv must not be empty"));
    }
    let pty = bool_param(params, "pty")?;
    let want_stdin = bool_param(params, "stdin")? || pty;
    let cols = dimension_param(params, "cols", 80)?;
    let rows = dimension_param(params, "rows", 24)?;
    if !pty && (params.get("cols").is_some() || params.get("rows").is_some()) {
        return Err(SvcError::invalid("cols/rows only apply with pty:true"));
    }
    let cwd = match params.get("cwd") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| SvcError::invalid("cwd must be a string"))?,
        ),
    };
    {
        let map = processes
            .lock()
            .map_err(|_| SvcError::internal("process table poisoned"))?;
        if map.len() >= MAX_PROCESSES_PER_CONNECTION {
            return Err(SvcError::too_large(format!(
                "already running {MAX_PROCESSES_PER_CONNECTION} processes on this connection"
            )));
        }
    }

    let handle = *next_handle;
    let spawned = if pty {
        spawn_pty(&argv, cwd, cols, rows, handle, writer)
    } else {
        spawn_pipe(&argv, cwd, want_stdin, handle, writer)
    }?;
    *next_handle += 1;
    let pid = spawned.child.id();
    if let Ok(mut map) = processes.lock() {
        map.insert(
            handle,
            ProcessEntry {
                pid,
                input: spawned.input,
                input_closed: false,
                pty_master: spawned.pty_master,
            },
        );
    }

    // Waiter: reap, forget, drain output, then report exit. Exit
    // therefore never overtakes output on the wire. (If a grandchild
    // inherits and holds stdout/stderr or the PTY slave open, exit
    // waits for that stream to close; the handle is already removed
    // from the table, so input/kill cannot target a dead child.)
    let mut child = spawned.child;
    let output_threads = spawned.output_threads;
    let writer = Arc::clone(writer);
    let processes = Arc::clone(processes);
    thread::spawn(move || {
        let code = child.wait().ok().and_then(|status| status.code());
        if let Ok(mut map) = processes.lock() {
            map.remove(&handle);
        }
        for thread in output_threads {
            let _ = thread.join();
        }
        send(
            &writer,
            &event("process.exit", json!({"handle": handle, "code": code})),
        );
    });

    let mut result = json!({
        "handle": handle,
        "pid": pid,
        "pty": pty,
        "stdin": want_stdin,
    });
    if pty {
        result["cols"] = json!(cols);
        result["rows"] = json!(rows);
    }
    Ok(result)
}

struct Spawned {
    child: Child,
    input: Option<Arc<Mutex<File>>>,
    pty_master: Option<OwnedFd>,
    output_threads: Vec<thread::JoinHandle<()>>,
}

fn spawn_pipe(
    argv: &[String],
    cwd: Option<&str>,
    want_stdin: bool,
    handle: u64,
    writer: &Writer,
) -> Result<Spawned, SvcError> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(if want_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child: Child = command
        .spawn()
        .map_err(|e| SvcError::internal(format!("cannot run {:?}: {e}", argv[0])))?;
    let input = child
        .stdin
        .take()
        .map(|stdin| Arc::new(Mutex::new(File::from(OwnedFd::from(stdin)))));
    let mut output_threads = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        output_threads.push(spawn_output_thread(
            stdout,
            "stdout",
            handle,
            Arc::clone(writer),
        ));
    }
    if let Some(stderr) = child.stderr.take() {
        output_threads.push(spawn_output_thread(
            stderr,
            "stderr",
            handle,
            Arc::clone(writer),
        ));
    }
    Ok(Spawned {
        child,
        input,
        pty_master: None,
        output_threads,
    })
}

fn spawn_pty(
    argv: &[String],
    cwd: Option<&str>,
    cols: u16,
    rows: u16,
    handle: u64,
    writer: &Writer,
) -> Result<Spawned, SvcError> {
    let winsize = nix::pty::Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // openpty + Command, not forkpty: this daemon is multithreaded
    // (one thread per connection plus output threads), and forking
    // it to exec a shell is exactly the unsafe pattern rust-terminal
    // avoids by forking before its event loop starts. pre_exec runs
    // in the forked child before exec; setsid + TIOCSCTTY there give
    // the slave as controlling terminal, so Ctrl-C etc. reach the
    // foreground process group through the line discipline.
    let pair = nix::pty::openpty(Some(&winsize), None)
        .map_err(|e| SvcError::internal(format!("cannot allocate PTY: {e}")))?;
    let master = pair.master;
    let slave = pair.slave;
    // The child must not inherit the master (it would keep the PTY
    // alive after the daemon side closes). stdio dups of the slave
    // clear CLOEXEC for fds 0/1/2 as usual.
    set_cloexec(&master)?;
    let slave_file = File::from(slave);
    let stdin = slave_file
        .try_clone()
        .map_err(|e| SvcError::internal(format!("cannot clone PTY slave: {e}")))?;
    let stdout = slave_file
        .try_clone()
        .map_err(|e| SvcError::internal(format!("cannot clone PTY slave: {e}")))?;

    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(slave_file))
        .env(
            "TERM",
            std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".to_string()),
        );
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    // SAFETY: the closure runs after fork, before exec, in the
    // child. It only calls setsid and ioctl(TIOCSCTTY) — no
    // allocation, no locks, no Rust runtime state — and returns an
    // io::Error on failure, which Command reports as spawn failure.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid().map_err(io::Error::from)?;
            if nix::libc::ioctl(0, nix::libc::TIOCSCTTY, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child: Child = command
        .spawn()
        .map_err(|e| SvcError::internal(format!("cannot run {:?}: {e}", argv[0])))?;

    // Parent side: one clone reads (output events), one writes
    // (process.input), the original stays for TIOCSWINSZ.
    let reader = File::from(
        master
            .try_clone()
            .map_err(|e| SvcError::internal(format!("cannot clone PTY master: {e}")))?,
    );
    let input_file = File::from(
        master
            .try_clone()
            .map_err(|e| SvcError::internal(format!("cannot clone PTY master: {e}")))?,
    );
    let output_threads = vec![spawn_output_thread(
        reader,
        "pty",
        handle,
        Arc::clone(writer),
    )];
    Ok(Spawned {
        child,
        input: Some(Arc::new(Mutex::new(input_file))),
        pty_master: Some(master),
        output_threads,
    })
}

fn set_cloexec(fd: &OwnedFd) -> Result<(), SvcError> {
    let flags = nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_GETFD)
        .map_err(|e| SvcError::internal(format!("cannot read PTY master flags: {e}")))?;
    nix::fcntl::fcntl(
        fd,
        nix::fcntl::FcntlArg::F_SETFD(
            nix::fcntl::FdFlag::from_bits_truncate(flags) | nix::fcntl::FdFlag::FD_CLOEXEC,
        ),
    )
    .map_err(|e| SvcError::internal(format!("cannot set PTY master CLOEXEC: {e}")))?;
    Ok(())
}

fn bool_param(params: &Value, name: &str) -> Result<bool, SvcError> {
    match params.get(name) {
        None => Ok(false),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| SvcError::invalid(format!("{name} must be a boolean"))),
    }
}

fn dimension_param(params: &Value, name: &str, default: u16) -> Result<u16, SvcError> {
    match params.get(name) {
        None => Ok(default),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| SvcError::invalid(format!("{name} must be an integer")))?;
            if n == 0 || n > 1000 {
                return Err(SvcError::invalid(format!(
                    "{name} must be between 1 and 1000"
                )));
            }
            Ok(n as u16)
        }
    }
}

fn handle_param(params: &Value, method: &str) -> Result<u64, SvcError> {
    params
        .get("handle")
        .and_then(Value::as_u64)
        .ok_or_else(|| SvcError::invalid(format!("{method} needs a \"handle\"")))
}

/// `process.input {handle, data_base64?, eof?}` — write to the
/// child's stdin pipe (started with `stdin:true`) or PTY
/// master. Same `process:run` grant as starting it: whoever
/// may run a process may type into it, nobody else.
///
/// `eof:true` half-closes stdin after the write (data may be
/// omitted for a bare EOF): the pipe write end is dropped, so
/// a pipe-mode child reading to EOF finishes instead of
/// hanging until killed. One-way — a later `process.input`
/// on the handle is `invalid`, distinct from the
/// started-without-stdin error. On a PTY, `eof` drops the
/// input clone only; the master stays open for resize, so
/// the child sees no hangup (send the Ctrl-D byte for that).
fn process_input(
    caps: &Capabilities,
    params: &Value,
    processes: &ProcessTable,
) -> Result<Value, SvcError> {
    if !caps.process_run() {
        return Err(SvcError::denied(
            "process.input needs the process:run grant",
        ));
    }
    let handle = handle_param(params, "process.input")?;
    let eof = bool_param(params, "eof")?;
    let data = match params.get("data_base64") {
        Some(value) => {
            let encoded = value.as_str().ok_or_else(|| {
                SvcError::invalid("process.input \"data_base64\" must be a string")
            })?;
            base64::decode(encoded)
                .map_err(|e| SvcError::invalid(format!("data_base64 is not valid base64: {e}")))?
        }
        None if eof => Vec::new(),
        None => {
            return Err(SvcError::invalid(
                "process.input needs \"data_base64\" (or eof:true for a bare EOF)",
            ))
        }
    };
    if data.len() > MAX_PROCESS_INPUT_BYTES {
        return Err(SvcError::too_large(format!(
            "process.input payload exceeds {MAX_PROCESS_INPUT_BYTES} bytes"
        )));
    }
    let input = {
        let map = processes
            .lock()
            .map_err(|_| SvcError::internal("process table poisoned"))?;
        match map.get(&handle) {
            None => {
                return Err(SvcError::not_found(format!(
                    "no running process with handle {handle} on this connection"
                )))
            }
            Some(entry) if entry.input_closed => {
                return Err(SvcError::invalid(
                    "process stdin is already closed (eof was sent); input is one-way",
                ))
            }
            Some(entry) => entry.input.clone(),
        }
    };
    let Some(input) = input else {
        return Err(SvcError::invalid(
            "process was started without stdin; pass stdin:true or pty:true to process.run",
        ));
    };
    {
        let mut file = input
            .lock()
            .map_err(|_| SvcError::internal("process input poisoned"))?;
        file.write_all(&data)
            .and_then(|()| file.flush())
            .map_err(|e| {
                if e.kind() == io::ErrorKind::BrokenPipe || e.raw_os_error() == Some(nix::libc::EIO)
                {
                    SvcError::not_found(format!(
                        "process with handle {handle} is no longer accepting input"
                    ))
                } else {
                    SvcError::internal(format!("cannot write process input: {e}"))
                }
            })?;
    }
    if eof {
        // Drop the table's reference; with this function's
        // clone gone too, the pipe write end closes and the
        // child reads EOF. Mark closed first so a racing
        // input gets the already-closed error, not a write
        // to a closing pipe.
        if let Ok(mut map) = processes.lock() {
            if let Some(entry) = map.get_mut(&handle) {
                entry.input = None;
                entry.input_closed = true;
            }
        }
        drop(input);
    }
    Ok(json!({"handle": handle, "bytes_written": data.len(), "eof": eof}))
}

/// `process.resize {handle, cols, rows}` — TIOCSWINSZ on the PTY
/// master plus SIGWINCH to the child's process group (the child is
/// session leader, so pgid == pid), matching rust-terminal.
fn process_resize(
    caps: &Capabilities,
    params: &Value,
    processes: &ProcessTable,
) -> Result<Value, SvcError> {
    if !caps.process_run() {
        return Err(SvcError::denied(
            "process.resize needs the process:run grant",
        ));
    }
    let handle = handle_param(params, "process.resize")?;
    let cols = dimension_param(params, "cols", 0)?;
    let rows = dimension_param(params, "rows", 0)?;
    if cols == 0 || rows == 0 {
        return Err(SvcError::invalid(
            "process.resize needs \"cols\" and \"rows\"",
        ));
    }
    let (pid, master) = {
        let map = processes
            .lock()
            .map_err(|_| SvcError::internal("process table poisoned"))?;
        match map.get(&handle) {
            None => {
                return Err(SvcError::not_found(format!(
                    "no running process with handle {handle} on this connection"
                )))
            }
            Some(entry) => (
                entry.pid,
                entry.pty_master.as_ref().and_then(|fd| fd.try_clone().ok()),
            ),
        }
    };
    let Some(master) = master else {
        return Err(SvcError::invalid(
            "process.resize only applies to a process started with pty:true",
        ));
    };
    let winsize = nix::pty::Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the ioctl writes a plain Winsize struct to the
    // kernel; the pointer is valid for the call.
    unsafe { tiocswinsz(master.as_raw_fd(), &winsize as *const nix::pty::Winsize) }
        .map_err(|e| SvcError::internal(format!("TIOCSWINSZ failed: {e}")))?;
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGWINCH,
    );
    Ok(json!({"handle": handle, "cols": cols, "rows": rows}))
}

fn spawn_output_thread(
    mut pipe: impl Read + Send + 'static,
    stream_name: &'static str,
    handle: u64,
    writer: Writer,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                // PTY master read after the child exits is EIO on
                // Linux: that is EOF, not an error worth logging.
                Err(e) if e.raw_os_error() == Some(nix::libc::EIO) => break,
                Err(_) => break,
                Ok(n) => {
                    send(
                        &writer,
                        &event(
                            "process.output",
                            json!({
                                "handle": handle,
                                "stream": stream_name,
                                "data_base64": base64::encode(&buf[..n]),
                            }),
                        ),
                    );
                }
            }
        }
    })
}

/// `process.kill {handle}` — SIGKILL the child; the waiter still
/// reports `process.exit` (code null).
fn process_kill(
    caps: &Capabilities,
    params: &Value,
    processes: &ProcessTable,
) -> Result<Value, SvcError> {
    if !caps.process_run() {
        return Err(SvcError::denied("process.kill needs the process:run grant"));
    }
    let handle = handle_param(params, "process.kill")?;
    let pid = processes
        .lock()
        .map_err(|_| SvcError::internal("process table poisoned"))?
        .get(&handle)
        .map(|entry| entry.pid);
    match pid {
        Some(pid) => {
            kill_pid(pid);
            Ok(json!({"handle": handle, "killed": true}))
        }
        None => Err(SvcError::not_found(format!(
            "no running process with handle {handle} on this connection"
        ))),
    }
}

fn kill_pid(pid: u32) {
    if let Some(pid) = rustix::process::Pid::from_raw(pid as i32) {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::Kill);
    }
}
