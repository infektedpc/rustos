//! `rust-services` daemon — hardware services for the
//! web-component shell. See the crate README for the protocol.
//!
//! Flags:
//!   --socket <path>    Unix socket to serve on
//!                      (default /run/rust-services.sock)
//!   --config <toml>    principal registry config file
//!                      ([[identities]] and/or legacy [tokens])
//!   --audit-log <path> append-only NDJSON audit file
//!                      (in-memory ring is always kept)
//!   --state-file <path>
//!                      append-only JSON-lines state file:
//!                      identity revocations, standing
//!                      denials, grant revocations persist
//!                      across restarts
//!   --grant-pending-timeout-secs <n>
//!                      grant request pending timeout
//!                      (default 300)
//!   --grant-rerequest-rate-limit-secs <n>
//!                      re-ask rate limit after a denial
//!                      (default 60)
//!   --dev-token <t>    DEV ONLY: this token grants EVERYTHING
//!                      (all services, read/write on /). For
//!                      bring-up on a dev box; never ship it in
//!                      an image or leave it running.
//!   --help
//!
//! Subcommand:
//!   hash-token         read a token from stdin (never argv,
//!                      so it stays out of shell history and
//!                      process listings) and print its
//!                      SHA-256 hex for `token_sha256` config

use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

use rust_services::{bind, serve, Auth, Config};

/// Print the daemon command line to stderr and exit 2.
/// Headless service; the shell UI reaches it over its socket.
fn usage() -> ! {
    eprintln!(
        "usage: rust-services [--socket <path>] [--config <toml>] \
         [--audit-log <path>] [--state-file <path>] \
         [--grant-pending-timeout-secs <n>] \
         [--grant-rerequest-rate-limit-secs <n>] [--dev-token <token>]\n       \
         rust-services hash-token   (token on stdin, SHA-256 hex on stdout)"
    );
    std::process::exit(2);
}

/// `rust-services hash-token`: mint a `token_sha256` config
/// value. The token arrives on stdin — never argv — and a
/// single trailing newline (the Enter key) is stripped.
fn hash_token() -> ! {
    let mut token = String::new();
    if std::io::stdin().read_to_string(&mut token).is_err() {
        eprintln!("[rust-services] hash-token: cannot read stdin");
        std::process::exit(1);
    }
    let token = token
        .strip_suffix('\n')
        .map(|t| t.strip_suffix('\r').unwrap_or(t))
        .unwrap_or(&token);
    if token.is_empty() {
        eprintln!("[rust-services] hash-token: empty token on stdin");
        std::process::exit(1);
    }
    println!(
        "{}",
        rust_services::sha256::hex(&rust_services::sha256::sha256(token.as_bytes()))
    );
    std::process::exit(0);
}

/// Parse a non-negative seconds value for `flag`, or print usage and
/// exit.
/// Headless argument helper.
fn parse_secs(flag: &str, value: Option<String>) -> u64 {
    match value.and_then(|v| v.parse::<u64>().ok()) {
        Some(secs) => secs,
        None => {
            eprintln!("[rust-services] {flag} needs a non-negative integer of seconds");
            usage();
        }
    }
}

/// Parse daemon flags and serve the capability-gated
/// hardware-services socket the desktop UI's approval cards and
/// grants flow through.
fn main() {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().map(String::as_str) == Some("hash-token") {
        hash_token();
    }

    let mut socket = PathBuf::from("/run/rust-services.sock");
    let mut config_path: Option<PathBuf> = None;
    let mut dev_token: Option<String> = None;
    let mut audit_log: Option<PathBuf> = None;
    let mut state_file: Option<PathBuf> = None;
    let mut grant_pending_timeout_secs: Option<u64> = None;
    let mut grant_rerequest_rate_limit_secs: Option<u64> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => socket = PathBuf::from(args.next().unwrap_or_else(|| usage())),
            "--config" => config_path = Some(PathBuf::from(args.next().unwrap_or_else(|| usage()))),
            "--dev-token" => dev_token = Some(args.next().unwrap_or_else(|| usage())),
            "--audit-log" => {
                audit_log = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())))
            }
            "--state-file" => {
                state_file = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())))
            }
            "--grant-pending-timeout-secs" => {
                grant_pending_timeout_secs =
                    Some(parse_secs("--grant-pending-timeout-secs", args.next()))
            }
            "--grant-rerequest-rate-limit-secs" => {
                grant_rerequest_rate_limit_secs =
                    Some(parse_secs("--grant-rerequest-rate-limit-secs", args.next()))
            }
            "--help" | "-h" => usage(),
            other => {
                eprintln!("[rust-services] unknown argument: {other}");
                usage();
            }
        }
    }

    let mut auth = Auth {
        dev_token,
        audit_log,
        state_file,
        grant_pending_timeout_secs,
        grant_rerequest_rate_limit_secs,
        ..Auth::default()
    };
    if let Some(path) = &config_path {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) => {
                eprintln!("[rust-services] cannot read config {}: {e}", path.display());
                std::process::exit(1);
            }
        };
        match Config::from_toml(&text) {
            Ok(config) => auth.config = config,
            Err(e) => {
                eprintln!("[rust-services] config {}: {e}", path.display());
                std::process::exit(1);
            }
        }
    }
    if auth.config.is_empty() && auth.dev_token.is_none() {
        eprintln!(
            "[rust-services] no tokens configured: pass --config <toml> \
             (or --dev-token for dev bring-up); refusing to serve nobody"
        );
        std::process::exit(1);
    }
    // Plaintext tokens still work, loudly: the config file
    // then holds working credentials. token_sha256 is the
    // fix (`rust-services hash-token` mints one).
    let plaintext = auth.config.plaintext_principals();
    if !plaintext.is_empty() {
        eprintln!(
            "[rust-services] WARNING: plaintext token(s) in config for {}; \
             prefer token_sha256 (mint with `rust-services hash-token`)",
            plaintext.join(", ")
        );
    }
    if auth.dev_token.is_some() {
        eprintln!(
            "[rust-services] WARNING: --dev-token is set; that token grants \
             EVERYTHING including read/write on /. Dev only."
        );
    }

    let listener = match bind(&socket) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("[rust-services] cannot bind {}: {e}", socket.display());
            std::process::exit(1);
        }
    };
    if let Some(path) = &auth.audit_log {
        println!("[rust-services] audit log: {}", path.display());
    }
    if let Some(path) = &auth.state_file {
        println!("[rust-services] state file: {}", path.display());
    }
    println!("[rust-services] serving on {}", socket.display());
    if let Err(e) = serve(listener, Arc::new(auth)) {
        eprintln!("[rust-services] serve failed: {e}");
        std::process::exit(1);
    }
}
