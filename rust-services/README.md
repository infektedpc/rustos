# rust-services — hardware services + principal registry

The services layer of the rustos web-component shell, and
the principal registry of the agentic OS (AGENTIC.md §3,
§10). The desktop is built from web components — tok-js in
Pluto on the hardware, or any browser over the internet —
and agents work alongside the human in the same session.
Nobody touches hardware directly. Human sessions,
components, agents, and tasks are all **principals** in one
registry; every one of them sends messages to this daemon,
which checks the principal's capability grants, does the
real work on Linux (files, processes, system info, seat),
and audit-logs every act, denials included. Same dispatch,
same gate, no back door.

```
  on the hardware                over the internet
  Pluto + tok-js                 any browser
        |                              |
  Unix socket                    WebSocket + login   <- later
        |                              |
        +------ same messages ---------+
                       |
              principal registry
        (who are you, what were you granted,
         when does it expire, revoked?)
                       |
              capability gate + audit log
                       |
              hardware services (Rust)
         files · processes · system · seat
                       |
              Linux kernel + drivers
                       |
                   hardware
```

The two doors speak **one protocol**: newline-delimited JSON.
JSON on both doors is deliberate — browsers speak it natively,
so the local and remote paths share one wire format and one
implementation. (`initctl` uses postcard because it is
local-only; this layer is not, so it is different on purpose.)
The versioning discipline is the house one: every message
carries `"v":1`, a wrong version gets a clean error, and client
input can never panic the daemon.

Current slice is the local door only: a Unix stream socket,
one thread per connection, no async runtime (matching the
rest of the tree).

## Principals

Four kinds, one registry (AGENTIC.md §3.1):

| Kind | Principal | Holds |
|---|---|---|
| `human` | `operator@seat0` | broad grants, approval authority |
| `component` | `component:terminal` | its manifest grants (manifests later; session scope until then) |
| `agent` | `agent:hello-nurse` | granted scopes + expiry |
| `task` | `task:keep-risky-green` | attenuated subset + budget (task objects later; `#n` instance suffix arrives with them) |

Config is TOML. Explicit identities are preferred; the
legacy token→grants table still parses, becoming `component`
principals named `component:legacy-1`, … in sorted-token
order, with no expiry:

```toml
[[identities]]
name = "operator"
kind = "human"
# Preferred: only the hash lives in config. Mint with
# `rust-services hash-token` (token on stdin, never argv).
token_sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
grants = ["agent:approve", "audit:read:all", "system:read",
          "files:read:/home/operator", "files:write:/home/operator",
          "process:list", "process:run", "seat:read"]

[[identities]]
name = "hello-nurse"
kind = "agent"
token = "another-long-random-token"
grants = ["system:read", "files:read:/home/operator",
          "process:run", "audit:read", "shell:act:terminal"]
expires_at = 1799999999   # optional, Unix seconds

# Legacy, still supported:
[tokens]
"some-long-random-token" = ["system:read"]
```

Bad grant strings, unknown kinds, duplicate names, and
duplicate tokens are startup errors, never silently dropped
(a plain token and a hash of the same token count as
duplicates). Tokens are compared without early exit and are
**never** echoed in any reply or audit entry.

**Hashed tokens** (`token_sha256`, Stage A2): exactly one of
`token` / `token_sha256` per identity. At hello the daemon
hashes the presented token (hand-rolled SHA-256, FIPS-vector
pinned) and constant-time-compares hashes, so the config
file no longer holds working credentials. Mint one with:

```sh
printf %s 'a-long-random-token' | rust-services hash-token
# or interactively: rust-services hash-token  (type token, Enter)
```

The token is read from stdin, never argv, so it stays out
of shell history and process listings; one trailing newline
is stripped. Plain `token` still parses for bring-up (and
legacy `[tokens]`), with a startup warning naming the
principals still on plaintext. Use long random tokens
either way; plaintext token *length* still leaks through
timing.

### Expiry and revoke

- **Expiry** (`expires_at`): an expired principal is denied
  visibly with error code `expired` — at hello (error +
  close) and mid-session. Mid-session the connection
  **stays open** so the agent sees why it stopped working
  and has a re-request path later; every further request
  gets the same visible denial. No silent renewal.
- **Revoke** (`identity.revoke`, needs `agent:approve`):
  immediate. Live connections of that principal get a
  `revoked` error and **close**; processes they spawned are
  killed; a fresh hello with the token is refused as
  `revoked`. Idempotent. Self-revoke takes effect on the
  caller's next request (its own reply still lands).
  Approved grants are dropped too. With `--state-file`
  (below) the revocation **persists across restarts**;
  without one it is runtime-only and a restart un-revokes.
- `identity.list` (needs `agent:approve`) shows every
  principal: kind, effective capabilities (config + live
  approved), approved grants, expiry, expired/revoked
  state, live connection count. Never tokens.

### Approval flow (Stage A2)

When a principal needs a grant it does not hold, it asks;
it never escalates silently and never retries in a loop
(AGENTIC.md §3.5). The approval card is host-side (tok-ui);
this daemon owns the protocol, the gate, and the record.

```
agent ── grant.request {grants, reason, ttl_secs?} ──▶ daemon
agent ◀── {request_id, status:"pending"} (immediate) ──
operator  ◀── event grant.requested {request_id, principal,
          grants, reason, ttl_secs, requested_at, deadline}
operator  ── grant.decide {request_id, decision, grants?, ttl_secs?}
agent ◀── event grant.decided {request_id, decision,
          grants, expires_at, uses_left}
```

- `grant.request` needs no grant beyond hello. `reason` is
  required, agent-supplied text for the card, marked as
  such. An identical already-pending request returns its
  existing `request_id` instead of stacking another card;
  at most 16 open requests per principal.
- `grant.requested` is pushed to live connections holding
  `agent:approve` — never to the requester's own
  connections, so the card cannot be rendered or dismissed
  by the requester. `grant.pending` (needs
  `agent:approve`) lists open requests for a card that
  arrives late.
- `grant.decide` (needs `agent:approve`):
  `decision:"approve"|"deny"|"never"`. **Self-approval is
  refused** even if the requester holds `agent:approve` —
  every decision on your own request, not just approve.
- **Attenuation**: approved grants must be a subset of
  requested (file roots prefix-confined beneath the
  requested root, component-wise; `shell:act:<component>`
  may narrow from `shell:act`; read never covers write).
  A superset approval is `invalid` and the request stays
  pending for a correct decision. Duration likewise only
  narrows: effective ttl is the narrower of requested and
  decided; omitting `ttl_secs` in decide means "as
  requested".
- **Durations**: `ttl_secs:"once"` (one matching use,
  `uses_left:1`, consumed when a request is authorized by
  that grant — config grants are always spent first, so a
  once-grant is never wasted on something already allowed),
  `ttl_secs:<seconds>`, or omitted/null for **session**
  (until revoke or daemon restart). Approved grants are
  session-scoped state, **never persisted**: a restart
  drops them and the agent asks again. No silent renewal.
- Approved grants are **live immediately** on the
  requester's existing connections — grant checks read the
  registry per request, no reconnect. Hello and
  `identity.list` report effective capabilities (config +
  live approved).
- **Expiry is visible**: the next use after an approved
  grant expires is denied with a message naming the
  expired grant and the `grant.request` re-request path,
  and the expiry itself is audit-logged (`grant.expired`)
  even if never used again.
- **Deny** is structured and final for that request;
  re-asking the identical grant set is rate-limited
  (default 60s, `--grant-rerequest-rate-limit-secs`) with
  error code `rate_limited`. A different ask is unaffected.
- **Never** creates a standing denial: an identical
  re-request (same principal, same grant set) is
  auto-denied immediately in the reply
  (`{status:"denied", decision:"never"}`), no card, and
  audit-logged. Standing denials persist in the state file.
- **Timeout**: a request nobody decides within the pending
  timeout (default 300s, `--grant-pending-timeout-secs`)
  gets a pushed `grant.decided` with
  `decision:"timeout"` and a `grant.timeout` audit entry.
  Timeout is not a denial: re-asking is not rate-limited.
- `grant.list {principal?}` shows live grants with
  `source:"config"|"approved"`, `expires_at`, `uses_left`
  (approved entries also carry `approved_by`/`approved_at`/
  `request_id`) — the Settings → Agents data. Own grants
  need no authority; another principal's need
  `agent:approve`.
- `grant.revoke {principal, grant}` (needs
  `agent:approve`) removes an approved grant early,
  effective immediately. **Config grants are not removable
  this way** — they are the operator's standing decision;
  `identity.revoke` is the hammer. The revocation is
  recorded in the state file and shown in `grant.list` as
  `revoked_grants`; a fresh human approval of the same
  grant supersedes the record.

### State file (revoke persistence)

`--state-file <path>`: append-only JSON lines recording
identity revocations, standing denials, and grant
revocations, loaded at startup so a restart does not
un-revoke:

```json
{"type":"identity_revoke","principal":"agent:gone","ts":1799999999}
{"type":"standing_denial","principal":"agent:noisy","grants":["process:run"],"ts":1799999999}
{"type":"grant_revoke","principal":"agent:temp","grant":"system:read","ts":1799999999}
```

A malformed existing state file is a **startup error** —
running with revocations silently forgotten is exactly
what the file exists to prevent. A runtime append failure
never blocks a request: it increments a counter surfaced
as `state_write_dropped` in `audit.list`, same discipline
as audit drops. Approved grants and pending requests are
**not** in the state file (session-scoped, above), and
neither is the deny rate limit.

## Protocol

One JSON object per line (NDJSON). Hard cap: **1 MiB per line**;
an oversize line gets a `too_large` error and that connection
closes — the daemon keeps serving everyone else.

### Hello (first message, required)

```json
{"v":1,"type":"hello","token":"..."}
```

Reply names the principal and its scope:

```json
{"v":1,"id":null,"type":"reply","ok":true,
 "result":{"principal":"agent:hello-nurse","kind":"agent",
           "capabilities":["system:read","audit:read"],
           "expires_at":1799999999}}
```

Unknown token, expired or revoked principal, missing hello,
or wrong version: one error reply, then the connection
closes. Every hello outcome is audit-logged.

### Requests and replies

```json
{"v":1,"id":7,"type":"request","method":"files.list","params":{"path":"/home/operator"}}
{"v":1,"id":7,"type":"reply","ok":true,"result":{"path":"/home/operator","entries":[...]}}
{"v":1,"id":8,"type":"reply","ok":false,"error":{"code":"denied","message":"..."}}
```

Error codes: `denied` (no grant, path outside the granted
roots, unknown token, self-approval), `expired`, `revoked`,
`rate_limited` (identical grant re-ask too soon after a
denial, or too many requests pending), `not_found`,
`invalid` (malformed message/params, unknown method,
relative path, superset approval), `too_large` (oversize
line or payload, too many processes), `internal` (the
system call failed), `version` (missing or unsupported
`"v"`). Denial is always visible and structured — never a
silent nothing.

### Events

Unsolicited, interleaved with replies on the same connection:

```json
{"v":1,"type":"event","event":"process.output","data":{"handle":1,"stream":"stdout","data_base64":"aGkK"}}
{"v":1,"type":"event","event":"process.exit","data":{"handle":1,"code":0}}
```

Approval events: `grant.requested` (to `agent:approve`
holders) and `grant.decided` (to the requester) — shapes
in the approval-flow section above and in
`services.describe`.

`code` is `null` when the process was killed by a signal.
`process.exit` is sent only after the output streams have been
drained, so exit never overtakes output on the wire. (If a
grandchild inherits and holds stdout/stderr or the PTY slave
open, exit waits for that stream to close.) In PTY mode the
merged stream name is `"pty"`; pipe mode keeps `"stdout"` /
`"stderr"` separate.

### Capabilities

One grant vocabulary across services and shell (AGENTIC.md
§3.3) — a badge reads the same everywhere. Every grant
parses here even where enforcement is host-side, so an
unknown grant is a startup error. `services.describe`
returns this vocabulary with plain-words meanings; badges
derive from the actual grant set, never self-described.

| Grant | Allows | Enforced |
|---|---|---|
| `system:read` | `system.info` | services |
| `files:read:<root>` | `files.list` / `files.read` / `files.stat` under `<root>` | services |
| `files:write:<root>` | `files.write` under `<root>` | services |
| `process:list` | `process.list` | services |
| `process:run` | `process.run` / `process.input` / `process.resize` / `process.kill` | services |
| `seat:read` | `seat.info` | services |
| `shell:read` | shell state snapshot + diff subscription | host |
| `shell:act` | dispatch to any component | host |
| `shell:act:<component>` | dispatch to that component only | host |
| `shell:window` | open/focus/minimize/maximize/close/move/resize | host |
| `agent:task` | create/stop own tasks | host |
| `agent:approve` | approval authority: `grant.pending`/`decide`/`revoke`, `identity.revoke`, `identity.list`, approval cards. Human only, in practice | services + host |
| `audit:read` | `audit.list`, own entries only | services |
| `audit:read:all` | `audit.list`, everyone's entries | services |
| `net:connect:<host>` | future network service, per-host | future |
| `session:handoff` | take/relinquish the session | host |

`process:run` is the sharpest grant in the box — effectively
"run code as this user" — so it is never implied by
`shell:act` and never granted remotely by default.

File paths must be absolute and are **confined to the granted
root**: the canonical target must sit under the canonical root,
so `..` and symlink escapes are rejected. For a write to a
not-yet-existing file, the canonical parent is checked.

### Methods

`services.describe` returns the machine-readable catalogue —
methods with params and required grants, events, error
codes, the grant vocabulary — generated from the same table
dispatch uses, so it cannot drift from reality. It needs no
grant beyond hello: an agent must be able to discover the
API it is allowed to use, and the catalogue reveals nothing
about who holds what. (Expired/revoked principals are still
denied, visibly, like everything else.)

- `system.info` → `{hostname, kernel, uptime_seconds,
  memory_total_bytes, memory_available_bytes, cpu_count}` from
  `/proc`. Missing sources degrade to null/0, not errors.
- `files.list {path}` → `{path, entries:[{name, kind, size,
  modified_unix}]}` sorted by name. `kind` is
  `file|dir|symlink|other`.
- `files.read {path, max_bytes?}` → `{path, size, truncated,
  data_base64}`. Default cap 256 KiB, hard ceiling 4 MiB.
- `files.write {path, data_base64}` → `{path, bytes_written}`.
  Creates or truncates; parent must exist; payload cap 4 MiB.
- `files.stat {path}` → `{path, kind, size, modified_unix,
  readonly}`.
- `process.list` → `{processes:[{pid, name, state, ppid}]}`
  from `/proc`.
- `process.run {argv:[...], cwd?, stdin?, pty?, cols?, rows?}` →
  `{handle, pid, pty, stdin, cols?, rows?}`. argv is exec'd
  directly, **never through a shell**. Max 8 concurrent per
  connection; disconnect or revoke kills them.
  - Pipe mode (default): stdout/stderr stream separately.
    stdin is `/dev/null` unless `stdin:true`, which opens a
    pipe for `process.input`. Opt-in preserves EOF-on-stdin for
    existing command-at-a-time clients.
  - PTY mode (`pty:true`, cols/rows default 80×24, each
    1–1000): the child is a session leader with the PTY slave
    as controlling terminal and stdin/stdout/stderr; merged
    output streams as stream `"pty"`. This is the real-shell
    path: line discipline, job control, Ctrl-C, `stty size`.
- `process.input {handle, data_base64?, eof?}` →
  `{handle, bytes_written, eof}`. Writes to the stdin pipe
  (`stdin:true`) or PTY master (`pty:true`); payload cap
  256 KiB. `eof:true` half-closes stdin after the write
  (data may be omitted for a bare EOF): a pipe-mode child
  reading to EOF finishes instead of hanging until killed.
  One-way — later input is `invalid`. On a PTY, `eof` only
  drops the input side; the master stays open for resize,
  so send the Ctrl-D byte for terminal EOF. A dead handle
  is `not_found`; a process started without stdin is
  `invalid`. Same `process:run` grant.
- `process.resize {handle, cols, rows}` →
  `{handle, cols, rows}`. PTY only: `TIOCSWINSZ` on the master
  plus `SIGWINCH` to the child's process group.
- `process.kill {handle}` → `{handle, killed:true}` (SIGKILL).
- `seat.info` → `{drm_cards, drm_connectors:[{name,status}],
  input_devices}` — an honest read-only snapshot from
  `/sys/class/drm` and `/proc/bus/input/devices`. Empty lists
  on a machine with no GPU; never fake data.
- `identity.list` → `{principals:[{principal, kind,
  capabilities, expires_at, expired, revoked,
  live_connections}]}`. Needs `agent:approve`.
- `identity.revoke {principal}` → `{principal, revoked,
  already_revoked, connections_closed, processes_killed}`.
  Needs `agent:approve`.
- `audit.list {limit?, since_seq?}` → `{entries, dropped,
  evicted, capacity, next_seq, state_write_dropped}`. `limit` default 100,
  ceiling 1000. With `since_seq`, the first `limit` entries
  after it (polling); without, the most recent `limit`.
  Oldest first either way.
- `grant.request {grants, reason, ttl_secs?}` →
  `{request_id, status:"pending"}` (or
  `{status:"denied", decision:"never"}` under a standing
  denial; `rate_limited` error after a recent denial).
- `grant.pending` → `{requests:[{request_id, principal,
  grants, reason, ttl_secs, requested_at, deadline}]}`.
  Needs `agent:approve`.
- `grant.decide {request_id, decision, grants?, ttl_secs?}`
  → `{request_id, decision, principal, grants, expires_at,
  uses_left}`. Needs `agent:approve`; self-decision refused.
- `grant.list {principal?}` → `{principal, grants:[{grant,
  source, expires_at, uses_left, ...}], revoked_grants}`.
- `grant.revoke {principal, grant}` → `{principal, grant,
  revoked, removed}`. Needs `agent:approve`; approved
  grants only.
- `services.describe` → the catalogue described above.

## Audit log

Every hello outcome and every request appends one entry —
denials first-class, never absence-of-entry (AGENTIC.md §10).
One JSON object per line in the file, same shape in
`audit.list` replies:

```json
{"seq":413,"ts":"2026-12-16T23:52:03+00:00",
 "principal":"agent:hello-nurse","act":"services",
 "method":"files.write","path":"/home/operator/notes.txt",
 "data_bytes":128,"result":"denied","code":"denied",
 "prev_hash":"…","hash":"…"}
```

- `result` is `ok`, `denied` (codes `denied`/`expired`/
  `revoked`/`rate_limited`/`timeout`), or `error`
  (everything else); `code` carries the specific error code
  when not ok. Approval transitions are entries too:
  `grant.request`, `grant.decide` (with `decision`),
  `grant.never` (standing-denial auto-deny), `grant.timeout`,
  `grant.expired`, `grant.revoke`, and a `grant_consumed`
  field on the act a once-grant authorized.
- **Hash-chained**: each entry's `hash` is SHA-256 over its
  canonical JSON including `prev_hash`, so tampering with
  history breaks the chain. Hand-rolled SHA-256, FIPS
  test-vector pinned, no new dependency. Verification is
  `verify_chain` in the library today; a host command later.
- **Redacted by whitelist**: paths and argv are logged (the
  human sees what was touched); file contents and process
  input are byte counts only, never contents; unknown
  methods log no params; tokens never appear.
- `ts` is ISO 8601 UTC with explicit `+00:00` offset — the
  daemon carries no timezone database, and the offset makes
  it unambiguous; viewers render local time.
- Storage: bounded in-memory ring (4096 entries, evictions
  counted) plus optional append-only file via
  `--audit-log <path>`. Failing to *open* the file is a
  startup error; a runtime write failure never blocks or
  fails the request — it increments `dropped`, surfaced in
  `audit.list` metadata so holes are visible.
- `audit:read` sees only the caller's own entries;
  `audit:read:all` sees everyone's. The `audit.list` call
  itself is logged after it answers, so it appears in the
  *next* listing.

## Running it

```sh
cargo run --release -- --socket /run/rust-services.sock \
    --config config.toml --audit-log /var/log/rust-services-audit.ndjson \
    --state-file /var/lib/rust-services/state.ndjson
```

Flags: `--socket <path>` (default `/run/rust-services.sock`),
`--config <toml>`, `--audit-log <path>`,
`--state-file <path>`, `--grant-pending-timeout-secs <n>`
(default 300), `--grant-rerequest-rate-limit-secs <n>`
(default 60), `--dev-token <t>`. Subcommand:
`rust-services hash-token` (token on stdin, SHA-256 hex on
stdout).

`--dev-token` is **dev only**: that token is principal
`dev@seat0` granting everything, including read/write on
`/` and `agent:approve`. It exists for bring-up on a dev
box. Never ship it in an image or leave it running. With no
config and no dev token the daemon refuses to start (serving
nobody is a config mistake, not a mode).

A stale socket file is cleaned up on start; if a live daemon
already serves the path, startup fails cleanly instead of
taking over.

### Manual test

```sh
cargo run -- --socket /tmp/services.sock --dev-token dev &
python3 - <<'EOF'
import socket, json
s = socket.socket(socket.AF_UNIX)
s.connect("/tmp/services.sock")
f = s.makefile("rw")
def send(m):
    f.write(json.dumps(m) + "\n"); f.flush()
    print(f.readline().strip())
send({"v":1,"type":"hello","token":"dev"})
send({"v":1,"id":1,"type":"request","method":"services.describe","params":{}})
send({"v":1,"id":2,"type":"request","method":"identity.list","params":{}})
send({"v":1,"id":3,"type":"request","method":"audit.list","params":{"limit":10}})
EOF
```

## What is NOT here (yet)

- **No tasks as objects.** `task` principals parse and can
  connect from config, but there is no task registry,
  budgets, `task.list`/`task.stop`, or `#n` instance minting
  yet (AGENTIC.md Stage A4). Process handles are the seam
  tasks will wrap.
- **No rate/budget enforcement** beyond the grant
  re-request limit, and **no secret input kind** — both are
  Stage A2 items in AGENTIC.md that are not in this slice.
  The approval flow, attenuation, hashed tokens, and
  revoke persistence are here; budgets wait for tasks.
- **No component manifests.** Components share session scope
  until Stage A3; `shell:act` is broader than it looks and
  the UI must say so.
- **No WebSocket door / remote narrowing.** The internet
  front door with login, TLS, and the remote grant ceiling
  is Stage A5. The protocol is already door-agnostic JSON.
- **No workspaces or desktop snapshots.** Stage A5.
- **No file-watch events.** `files.*` is request/reply only.
- **Token provisioning unsolved.** Hashed storage is here
  (`token_sha256`); how principals/tokens get into the
  initramfs is still owed. There is no token rotation or
  un-revoke method: rotating means editing config (and the
  state file, if a revocation must be lifted by hand).
- **Audit retention/rotation** is not implemented (ring +
  append-only file; rotate externally for now).
- **Not wired into rust-init / the initramfs.** No service
  manifest entry yet; run it by hand.
- **No network/power/packages services.** `net:connect:<host>`
  parses; nothing enforces it yet.
