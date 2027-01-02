//! End-to-end protocol tests over a real Unix socket: the daemon
//! runs in a thread, tests speak NDJSON exactly like a component
//! would.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use rust_services::{bind, serve, Auth, Config};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "rust-services-test-{}-{tag}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Start a daemon on a temp socket with the given config TOML.
fn start_daemon(config_toml: &str) -> PathBuf {
    let dir = temp_dir("sock");
    let socket = dir.join("services.sock");
    let auth = Auth {
        config: Config::from_toml(config_toml).unwrap(),
        ..Auth::default()
    };
    let listener = bind(&socket).unwrap();
    std::thread::spawn(move || {
        let _ = serve(listener, Arc::new(auth));
    });
    socket
}

/// Start a daemon with a fully-built Auth (dev token, audit
/// file, ...).
fn start_daemon_auth(auth: Auth) -> PathBuf {
    let dir = temp_dir("sock");
    let socket = dir.join("services.sock");
    let listener = bind(&socket).unwrap();
    std::thread::spawn(move || {
        let _ = serve(listener, Arc::new(auth));
    });
    socket
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl Client {
    fn connect(socket: &PathBuf) -> Client {
        let stream = UnixStream::connect(socket).unwrap();
        // 30s, not 10: under a parallel gate on a contended
        // box a process.exit / grant.decided event can take
        // longer than 10s to arrive (observed 2026-12-26:
        // approval_flow timed out in the full gate, passed
        // alone in 2.4s). The timeout exists to catch a hung
        // daemon, not to grade scheduler latency.
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let writer = stream.try_clone().unwrap();
        Client {
            reader: BufReader::new(stream),
            writer,
            next_id: 1,
        }
    }

    fn send_raw(&mut self, line: &str) {
        writeln!(self.writer, "{line}").unwrap();
    }

    fn send(&mut self, msg: &Value) {
        self.send_raw(&msg.to_string());
    }

    /// Next message, or None on EOF/close.
    fn recv(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(line.trim()).unwrap()),
            Err(_) => None,
        }
    }

    fn hello(&mut self, token: &str) -> Value {
        self.send(&json!({"v": 1, "type": "hello", "token": token}));
        self.recv().expect("hello reply")
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({
            "v": 1, "id": id, "type": "request", "method": method, "params": params,
        }));
        // Events may interleave; skip until our reply arrives.
        loop {
            let msg = self.recv().expect("reply");
            if msg["type"] == "reply" && msg["id"] == id {
                return msg;
            }
        }
    }

    /// Read until an event with this name arrives; returns it plus
    /// every process.output payload seen on the way, decoded.
    /// Read process.output events until `needle` appears in the
    /// accumulated bytes. Returns bytes + stream names seen.
    fn wait_output(&mut self, needle: &[u8]) -> (Vec<u8>, Vec<String>) {
        let mut output = Vec::new();
        let mut streams = Vec::new();
        loop {
            if output.windows(needle.len()).any(|window| window == needle) {
                return (output, streams);
            }
            let msg = self.recv().expect("process output event");
            if msg["type"] == "event" && msg["event"] == "process.output" {
                streams.push(msg["data"]["stream"].as_str().unwrap().to_string());
                let data = msg["data"]["data_base64"].as_str().unwrap();
                output.extend(rust_services::base64::decode(data).unwrap());
            }
        }
    }

    fn wait_event(&mut self, name: &str) -> (Value, Vec<u8>) {
        let mut output = Vec::new();
        loop {
            let msg = self.recv().expect("event");
            if msg["type"] == "event" && msg["event"] == "process.output" {
                let data = msg["data"]["data_base64"].as_str().unwrap();
                output.extend(rust_services::base64::decode(data).unwrap());
            }
            if msg["type"] == "event" && msg["event"] == name {
                return (msg, output);
            }
        }
    }
}

#[test]
fn hello_grants_and_system_info_round_trip() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"system:read\"]\n");
    let mut client = Client::connect(&socket);
    let hello = client.hello("tok");
    assert_eq!(hello["ok"], true);
    assert_eq!(hello["result"]["capabilities"], json!(["system:read"]));

    let reply = client.request("system.info", json!({}));
    assert_eq!(reply["ok"], true);
    let info = &reply["result"];
    assert!(info["cpu_count"].as_u64().unwrap() >= 1);
    assert!(info["uptime_seconds"].as_f64().unwrap() >= 0.0);
    assert!(info["memory_total_bytes"].is_u64());
}

#[test]
fn bad_token_rejected_and_connection_closed() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"system:read\"]\n");
    let mut client = Client::connect(&socket);
    let reply = client.hello("wrong");
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "denied");
    assert!(
        client.recv().is_none(),
        "connection must close after bad hello"
    );
}

#[test]
fn request_before_hello_rejected() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"system:read\"]\n");
    let mut client = Client::connect(&socket);
    client
        .send(&json!({"v": 1, "id": 1, "type": "request", "method": "system.info", "params": {}}));
    let reply = client.recv().unwrap();
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "invalid");
    assert!(client.recv().is_none());
}

#[test]
fn wrong_version_rejected() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"system:read\"]\n");
    let mut client = Client::connect(&socket);
    client.send(&json!({"v": 99, "type": "hello", "token": "tok"}));
    let reply = client.recv().unwrap();
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "version");
    assert!(client.recv().is_none());
}

#[test]
fn garbage_line_does_not_kill_daemon() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"system:read\"]\n");
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);
    client.send_raw("this is not json {{{");
    let reply = client.recv().unwrap();
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "invalid");
    // Same connection still works...
    let reply = client.request("system.info", json!({}));
    assert_eq!(reply["ok"], true);
    // ...and so does a fresh one.
    let mut client2 = Client::connect(&socket);
    assert_eq!(client2.hello("tok")["ok"], true);
    assert_eq!(client2.request("system.info", json!({}))["ok"], true);
}

#[test]
fn capability_denial() {
    let dir = temp_dir("deny");
    let config = format!("[tokens]\n\"tok\" = [\"files:read:{}\"]\n", dir.display());
    let socket = start_daemon(&config);
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);

    // No process:run grant.
    let reply = client.request("process.run", json!({"argv": ["/bin/true"]}));
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "denied");

    // No system:read grant.
    let reply = client.request("system.info", json!({}));
    assert_eq!(reply["error"]["code"], "denied");

    // files.read outside the granted root.
    let reply = client.request("files.read", json!({"path": "/etc/hostname"}));
    assert_eq!(reply["error"]["code"], "denied");

    // files.write with only a read grant.
    let target = dir.join("x.txt");
    let reply = client.request(
        "files.write",
        json!({"path": target.to_string_lossy(), "data_base64": "aGk="}),
    );
    assert_eq!(reply["error"]["code"], "denied");
    assert!(!target.exists());
}

#[test]
fn path_confinement_dotdot_and_symlink_escape() {
    let root = temp_dir("root");
    let outside = temp_dir("outside");
    std::fs::write(outside.join("secret.txt"), "secret").unwrap();
    std::fs::write(root.join("ok.txt"), "ok").unwrap();
    // Symlink inside the root pointing outside it.
    std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("escape.txt")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("escape-dir")).unwrap();

    let config = format!(
        "[tokens]\n\"tok\" = [\"files:read:{0}\", \"files:write:{0}\"]\n",
        root.display()
    );
    let socket = start_daemon(&config);
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);

    // Inside the root: fine.
    let reply = client.request(
        "files.read",
        json!({"path": root.join("ok.txt").to_string_lossy()}),
    );
    assert_eq!(reply["ok"], true);

    // .. escape.
    let dotdot = format!(
        "{}/../{}/secret.txt",
        root.display(),
        outside.file_name().unwrap().to_string_lossy()
    );
    let reply = client.request("files.read", json!({"path": dotdot}));
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "denied");

    // Symlink file escape.
    let reply = client.request(
        "files.read",
        json!({"path": root.join("escape.txt").to_string_lossy()}),
    );
    assert_eq!(reply["error"]["code"], "denied");

    // Symlink dir escape, read and write.
    let reply = client.request(
        "files.read",
        json!({"path": root.join("escape-dir/secret.txt").to_string_lossy()}),
    );
    assert_eq!(reply["error"]["code"], "denied");
    let reply = client.request(
        "files.write",
        json!({
            "path": root.join("escape-dir/planted.txt").to_string_lossy(),
            "data_base64": "aGk=",
        }),
    );
    assert_eq!(reply["error"]["code"], "denied");
    assert!(!outside.join("planted.txt").exists());
}

#[test]
fn files_list_read_write_stat() {
    let dir = temp_dir("files");
    let config = format!(
        "[tokens]\n\"tok\" = [\"files:read:{0}\", \"files:write:{0}\"]\n",
        dir.display()
    );
    let socket = start_daemon(&config);
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);

    // Write a new file, then read it back.
    let target = dir.join("hello.txt");
    let reply = client.request(
        "files.write",
        json!({
            "path": target.to_string_lossy(),
            "data_base64": rust_services::base64::encode(b"hello services"),
        }),
    );
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"]["bytes_written"], 14);

    let reply = client.request("files.read", json!({"path": target.to_string_lossy()}));
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"]["size"], 14);
    assert_eq!(reply["result"]["truncated"], false);
    let data =
        rust_services::base64::decode(reply["result"]["data_base64"].as_str().unwrap()).unwrap();
    assert_eq!(data, b"hello services");

    // Truncation cap.
    let reply = client.request(
        "files.read",
        json!({"path": target.to_string_lossy(), "max_bytes": 5}),
    );
    assert_eq!(reply["result"]["truncated"], true);
    let data =
        rust_services::base64::decode(reply["result"]["data_base64"].as_str().unwrap()).unwrap();
    assert_eq!(data, b"hello");

    // Stat + list.
    let reply = client.request("files.stat", json!({"path": target.to_string_lossy()}));
    assert_eq!(reply["result"]["kind"], "file");
    assert_eq!(reply["result"]["size"], 14);

    let reply = client.request("files.list", json!({"path": dir.to_string_lossy()}));
    assert_eq!(reply["ok"], true);
    let entries = reply["result"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"], "hello.txt");
    assert_eq!(entries[0]["kind"], "file");
    assert_eq!(entries[0]["size"], 14);

    // Missing file is not_found, relative path is invalid.
    let reply = client.request(
        "files.read",
        json!({"path": dir.join("nope.txt").to_string_lossy()}),
    );
    assert_eq!(reply["error"]["code"], "not_found");
    let reply = client.request("files.read", json!({"path": "relative.txt"}));
    assert_eq!(reply["error"]["code"], "invalid");
}

#[test]
fn process_run_streams_output_and_exit() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"process:run\", \"process:list\"]\n");
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);

    let reply = client.request(
        "process.run",
        json!({"argv": ["/bin/echo", "hello from a process"]}),
    );
    assert_eq!(reply["ok"], true);
    let handle = reply["result"]["handle"].as_u64().unwrap();

    let (exit, output) = client.wait_event("process.exit");
    assert_eq!(exit["data"]["handle"], handle);
    assert_eq!(exit["data"]["code"], 0);
    assert_eq!(output, b"hello from a process\n");

    // Non-zero exit code is reported, not hidden.
    let reply = client.request("process.run", json!({"argv": ["/bin/false"]}));
    assert_eq!(reply["ok"], true);
    let (exit, _) = client.wait_event("process.exit");
    assert_eq!(exit["data"]["code"], 1);

    // process.list sees at least this test process.
    let reply = client.request("process.list", json!({}));
    assert_eq!(reply["ok"], true);
    let processes = reply["result"]["processes"].as_array().unwrap();
    assert!(processes
        .iter()
        .any(|p| p["pid"].as_u64() == Some(std::process::id() as u64)));
}

#[test]
fn process_kill_works() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"process:run\"]\n");
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);

    let reply = client.request("process.run", json!({"argv": ["/bin/sleep", "60"]}));
    assert_eq!(reply["ok"], true);
    let handle = reply["result"]["handle"].as_u64().unwrap();

    let reply = client.request("process.kill", json!({"handle": handle}));
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"]["killed"], true);

    let (exit, _) = client.wait_event("process.exit");
    assert_eq!(exit["data"]["handle"], handle);
    assert!(
        exit["data"]["code"].is_null(),
        "killed by signal: code is null"
    );

    // Killing it again is a clean not_found.
    let reply = client.request("process.kill", json!({"handle": handle}));
    assert_eq!(reply["error"]["code"], "not_found");
}

#[test]
fn seat_info_shape() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"seat:read\"]\n");
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);
    let reply = client.request("seat.info", json!({}));
    assert_eq!(reply["ok"], true);
    // Honest snapshot: arrays, possibly empty on a VM with no GPU.
    assert!(reply["result"]["drm_cards"].is_array());
    assert!(reply["result"]["drm_connectors"].is_array());
    assert!(reply["result"]["input_devices"].is_array());
}

#[test]
fn oversize_line_closes_only_that_connection() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"system:read\"]\n");
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);
    let huge = "x".repeat(rust_services::MAX_LINE_BYTES + 1);
    client.send_raw(&huge);
    let reply = client.recv().unwrap();
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "too_large");
    assert!(
        client.recv().is_none(),
        "oversize line closes the connection"
    );

    // The daemon is unharmed.
    let mut client2 = Client::connect(&socket);
    assert_eq!(client2.hello("tok")["ok"], true);
    assert_eq!(client2.request("system.info", json!({}))["ok"], true);
}

#[test]
fn process_pty_shell_input_resize_and_exit() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"process:run\"]\n");
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);

    let reply = client.request(
        "process.run",
        json!({"argv": ["/bin/sh"], "pty": true, "cols": 80, "rows": 24}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["pty"], true);
    assert_eq!(reply["result"]["cols"], 80);
    assert_eq!(reply["result"]["rows"], 24);
    let handle = reply["result"]["handle"].as_u64().unwrap();

    // The echoed command itself does not contain the contiguous
    // needle; only the shell's actual output does.
    let reply = client.request(
        "process.input",
        json!({
            "handle": handle,
            "data_base64": rust_services::base64::encode(b"printf 'h'; printf 'i\\n'\n"),
        }),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let (output, streams) = client.wait_output(b"hi\r\n");
    assert!(String::from_utf8_lossy(&output).contains("hi"));
    assert!(!streams.is_empty());
    assert!(streams.iter().all(|stream| stream == "pty"));

    // Resize is observable by the shell, not just accepted.
    let reply = client.request(
        "process.resize",
        json!({"handle": handle, "cols": 100, "rows": 40}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let reply = client.request(
        "process.input",
        json!({
            "handle": handle,
            "data_base64": rust_services::base64::encode(b"stty size\n"),
        }),
    );
    assert_eq!(reply["ok"], true);
    let (output, _) = client.wait_output(b"40 100");
    assert!(String::from_utf8_lossy(&output).contains("40 100"));

    let reply = client.request(
        "process.input",
        json!({
            "handle": handle,
            "data_base64": rust_services::base64::encode(b"exit\n"),
        }),
    );
    assert_eq!(reply["ok"], true);
    let (exit, _) = client.wait_event("process.exit");
    assert_eq!(exit["data"]["handle"], handle);
    assert_eq!(exit["data"]["code"], 0);

    // Input/resize to the dead handle are clean not_found errors.
    let reply = client.request(
        "process.input",
        json!({"handle": handle, "data_base64": "aGk="}),
    );
    assert_eq!(reply["error"]["code"], "not_found");
    let reply = client.request(
        "process.resize",
        json!({"handle": handle, "cols": 80, "rows": 24}),
    );
    assert_eq!(reply["error"]["code"], "not_found");
}

#[test]
fn process_pipe_stdin_input() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"process:run\"]\n");
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);

    // Without stdin:true, input is a clean invalid (EOF semantics
    // for existing command-at-a-time clients are preserved).
    let reply = client.request("process.run", json!({"argv": ["/bin/sleep", "60"]}));
    let no_stdin = reply["result"]["handle"].as_u64().unwrap();
    let reply = client.request(
        "process.input",
        json!({"handle": no_stdin, "data_base64": "aGk="}),
    );
    assert_eq!(reply["error"]["code"], "invalid");
    let reply = client.request(
        "process.resize",
        json!({"handle": no_stdin, "cols": 80, "rows": 24}),
    );
    assert_eq!(reply["error"]["code"], "invalid");
    assert_eq!(
        client.request("process.kill", json!({"handle": no_stdin}))["ok"],
        true
    );
    let _ = client.wait_event("process.exit");

    let reply = client.request("process.run", json!({"argv": ["/bin/cat"], "stdin": true}));
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"]["stdin"], true);
    let handle = reply["result"]["handle"].as_u64().unwrap();
    let reply = client.request(
        "process.input",
        json!({
            "handle": handle,
            "data_base64": rust_services::base64::encode(b"hello pipe\n"),
        }),
    );
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"]["bytes_written"], 11);
    let (output, streams) = client.wait_output(b"hello pipe\n");
    assert_eq!(output, b"hello pipe\n");
    assert!(streams.iter().all(|stream| stream == "stdout"));

    assert_eq!(
        client.request("process.kill", json!({"handle": handle}))["ok"],
        true
    );
    let (exit, _) = client.wait_event("process.exit");
    assert!(exit["data"]["code"].is_null());

    // eof:true half-closes stdin: cat reads to EOF and exits
    // 0 on its own — no kill needed (the old NOT-here gap).
    let reply = client.request("process.run", json!({"argv": ["/bin/cat"], "stdin": true}));
    let handle = reply["result"]["handle"].as_u64().unwrap();
    let reply = client.request(
        "process.input",
        json!({
            "handle": handle,
            "data_base64": rust_services::base64::encode(b"eof me\n"),
            "eof": true,
        }),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["bytes_written"], 7);
    assert_eq!(reply["result"]["eof"], true);
    let (exit, output) = client.wait_event("process.exit");
    assert_eq!(exit["data"]["code"], 0);
    assert_eq!(output, b"eof me\n");

    // Bare EOF (no data) on a sleeper: stdin closes, later
    // input is invalid (already closed, not no-stdin), and
    // neither data nor eof is invalid too.
    let reply = client.request(
        "process.run",
        json!({"argv": ["/bin/sleep", "60"], "stdin": true}),
    );
    let handle = reply["result"]["handle"].as_u64().unwrap();
    let reply = client.request("process.input", json!({"handle": handle}));
    assert_eq!(reply["error"]["code"], "invalid");
    let reply = client.request("process.input", json!({"handle": handle, "eof": true}));
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["bytes_written"], 0);
    let reply = client.request(
        "process.input",
        json!({"handle": handle, "data_base64": "aGk="}),
    );
    assert_eq!(reply["error"]["code"], "invalid");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("already closed"),
        "{reply}"
    );
    assert_eq!(
        client.request("process.kill", json!({"handle": handle}))["ok"],
        true
    );
    let _ = client.wait_event("process.exit");
}

#[test]
fn process_input_resize_denied_without_grant() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"system:read\"]\n");
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);
    for (method, params) in [
        ("process.input", json!({"handle": 1, "data_base64": "aGk="})),
        (
            "process.resize",
            json!({"handle": 1, "cols": 80, "rows": 24}),
        ),
    ] {
        let reply = client.request(method, params);
        assert_eq!(reply["ok"], false, "{method}: {reply}");
        assert_eq!(reply["error"]["code"], "denied", "{method}");
    }
}

#[test]
fn disconnect_kills_pty_and_pipe_processes() {
    let socket = start_daemon("[tokens]\n\"tok\" = [\"process:run\"]\n");
    let pids = {
        let mut client = Client::connect(&socket);
        assert_eq!(client.hello("tok")["ok"], true);
        let mut pids = Vec::new();
        for params in [
            json!({"argv": ["/bin/sleep", "60"]}),
            json!({"argv": ["/bin/sh"], "pty": true, "cols": 80, "rows": 24}),
        ] {
            let reply = client.request("process.run", params);
            assert_eq!(reply["ok"], true, "{reply}");
            pids.push(reply["result"]["pid"].as_u64().unwrap());
        }
        pids
        // client drops here: disconnect must kill both children
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    for pid in pids {
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "pid {pid} still alive after disconnect"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn hello_principal_shape_and_legacy_compat() {
    let socket = start_daemon(
        "[[identities]]\nname = \"hello-nurse\"\nkind = \"agent\"\n\
         token = \"agent-token\"\ngrants = [\"system:read\"]\n\
         expires_at = 1999999999\n\
         [tokens]\n\"legacy-token\" = [\"seat:read\"]\n",
    );
    let mut agent = Client::connect(&socket);
    let hello = agent.hello("agent-token");
    assert_eq!(hello["ok"], true, "{hello}");
    assert_eq!(hello["result"]["principal"], "agent:hello-nurse");
    assert_eq!(hello["result"]["kind"], "agent");
    assert_eq!(hello["result"]["capabilities"], json!(["system:read"]));
    assert_eq!(hello["result"]["expires_at"], 1999999999u64);
    assert!(
        !hello.to_string().contains("agent-token"),
        "token must never appear in a reply"
    );

    // Legacy [tokens] config still works, as a component
    // principal with a generated name and no expiry.
    let mut legacy = Client::connect(&socket);
    let hello = legacy.hello("legacy-token");
    assert_eq!(hello["ok"], true, "{hello}");
    assert_eq!(hello["result"]["principal"], "component:legacy-1");
    assert_eq!(hello["result"]["kind"], "component");
    assert_eq!(hello["result"]["capabilities"], json!(["seat:read"]));
    assert!(hello["result"]["expires_at"].is_null());
    assert_eq!(legacy.request("seat.info", json!({}))["ok"], true);
}

#[test]
fn expired_at_hello_rejected_and_closed() {
    let socket = start_daemon(
        "[[identities]]\nname = \"old-agent\"\nkind = \"agent\"\n\
         token = \"tok\"\ngrants = [\"system:read\"]\nexpires_at = 1000000000\n",
    );
    let mut client = Client::connect(&socket);
    let reply = client.hello("tok");
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "expired");
    assert!(client.recv().is_none(), "expired hello closes");
}

#[test]
fn mid_session_expiry_denied_connection_stays_open() {
    let config = format!(
        "[[identities]]\nname = \"short-agent\"\nkind = \"agent\"\n\
         token = \"tok\"\ngrants = [\"system:read\"]\nexpires_at = {}\n",
        now_unix() + 2
    );
    let socket = start_daemon(&config);
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("tok")["ok"], true);
    assert_eq!(client.request("system.info", json!({}))["ok"], true);

    std::thread::sleep(Duration::from_millis(2200));
    // Visible denial, and the connection stays open so the
    // agent sees why (AGENTIC.md §3.6): a second request gets
    // the same answer, not a dropped socket.
    let reply = client.request("system.info", json!({}));
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "expired");
    let reply = client.request("services.describe", json!({}));
    assert_eq!(reply["error"]["code"], "expired");
}

#[test]
fn revoke_flow_closes_connection_and_kills_processes() {
    let socket = start_daemon(
        "[[identities]]\nname = \"operator\"\nkind = \"human\"\n\
         token = \"operator-token\"\ngrants = [\"agent:approve\", \"audit:read:all\"]\n\
         [[identities]]\nname = \"hello-nurse\"\nkind = \"agent\"\n\
         token = \"agent-token\"\ngrants = [\"process:run\", \"system:read\"]\n",
    );
    let mut agent = Client::connect(&socket);
    assert_eq!(agent.hello("agent-token")["ok"], true);
    let reply = agent.request("process.run", json!({"argv": ["/bin/sleep", "60"]}));
    assert_eq!(reply["ok"], true, "{reply}");
    let pid = reply["result"]["pid"].as_u64().unwrap();

    // Non-admin cannot revoke or list the registry.
    let reply = agent.request("identity.revoke", json!({"principal": "operator@seat0"}));
    assert_eq!(reply["error"]["code"], "denied");
    let reply = agent.request("identity.list", json!({}));
    assert_eq!(reply["error"]["code"], "denied");

    let mut operator = Client::connect(&socket);
    let hello = operator.hello("operator-token");
    assert_eq!(hello["result"]["principal"], "operator@seat0");
    assert_eq!(hello["result"]["kind"], "human");

    // Registry shows both principals, agent connected, no tokens.
    let reply = operator.request("identity.list", json!({}));
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(!reply.to_string().contains("agent-token"));
    assert!(!reply.to_string().contains("operator-token"));
    let principals = reply["result"]["principals"].as_array().unwrap();
    assert_eq!(principals.len(), 2);
    let agent_entry = principals
        .iter()
        .find(|p| p["principal"] == "agent:hello-nurse")
        .unwrap();
    assert_eq!(agent_entry["revoked"], false);
    assert_eq!(agent_entry["live_connections"], 1);

    // Unknown principal is not_found; then the real revoke.
    let reply = operator.request("identity.revoke", json!({"principal": "agent:nobody"}));
    assert_eq!(reply["error"]["code"], "not_found");
    let reply = operator.request("identity.revoke", json!({"principal": "agent:hello-nurse"}));
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["revoked"], true);
    assert_eq!(reply["result"]["already_revoked"], false);
    assert_eq!(reply["result"]["connections_closed"], 1);
    assert_eq!(reply["result"]["processes_killed"], 1);

    // The agent's connection gets a revoked error, then EOF.
    // (A process.exit event for the killed sleep may arrive
    // first; read to EOF and check both happened.)
    let mut saw_revoked = false;
    while let Some(msg) = agent.recv() {
        if msg["ok"] == false && msg["error"]["code"] == "revoked" {
            saw_revoked = true;
        }
    }
    assert!(saw_revoked, "agent must see the revoked error before close");

    // Its spawned process is dead.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::path::Path::new(&format!("/proc/{pid}")).exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "pid {pid} survived revoke"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Revoke is idempotent; registry shows the state; a fresh
    // hello with the revoked token is refused as revoked.
    let reply = operator.request("identity.revoke", json!({"principal": "agent:hello-nurse"}));
    assert_eq!(reply["result"]["already_revoked"], true);
    let reply = operator.request("identity.list", json!({}));
    let agent_entry = reply["result"]["principals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["principal"] == "agent:hello-nurse")
        .unwrap()
        .clone();
    assert_eq!(agent_entry["revoked"], true);

    let mut agent2 = Client::connect(&socket);
    let reply = agent2.hello("agent-token");
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "revoked");
    assert!(agent2.recv().is_none());
}

#[test]
fn audit_redaction_split_and_chain() {
    let dir = temp_dir("audit");
    let config = format!(
        "[[identities]]\nname = \"operator\"\nkind = \"human\"\n\
         token = \"operator-token\"\ngrants = [\"agent:approve\", \"audit:read:all\"]\n\
         [[identities]]\nname = \"hello-nurse\"\nkind = \"agent\"\n\
         token = \"agent-token\"\n\
         grants = [\"files:read:{0}\", \"files:write:{0}\", \"audit:read\"]\n\
         [[identities]]\nname = \"terminal\"\nkind = \"component\"\n\
         token = \"term-token\"\ngrants = [\"system:read\"]\n",
        dir.display()
    );
    let socket = start_daemon(&config);

    let secret = b"TOPSECRET-CONTENT-12345";
    let mut agent = Client::connect(&socket);
    assert_eq!(agent.hello("agent-token")["ok"], true);
    let target = dir.join("notes.txt");
    let reply = agent.request(
        "files.write",
        json!({
            "path": target.to_string_lossy(),
            "data_base64": rust_services::base64::encode(secret),
        }),
    );
    assert_eq!(reply["ok"], true);
    // A denial: outside the granted root.
    let reply = agent.request("files.read", json!({"path": "/etc/hostname"}));
    assert_eq!(reply["error"]["code"], "denied");

    let mut term = Client::connect(&socket);
    assert_eq!(term.hello("term-token")["ok"], true);
    assert_eq!(term.request("system.info", json!({}))["ok"], true);
    // No audit grant at all.
    let reply = term.request("audit.list", json!({}));
    assert_eq!(reply["error"]["code"], "denied");

    // audit:read = own entries only.
    let reply = agent.request("audit.list", json!({"limit": 100}));
    assert_eq!(reply["ok"], true, "{reply}");
    let entries = reply["result"]["entries"].as_array().unwrap();
    assert!(!entries.is_empty());
    assert!(
        entries
            .iter()
            .all(|e| e["principal"] == "agent:hello-nurse"),
        "audit:read must only see own entries: {entries:?}"
    );
    let write_entry = entries
        .iter()
        .find(|e| e["method"] == "files.write")
        .expect("files.write audited");
    assert_eq!(write_entry["result"], "ok");
    assert_eq!(write_entry["act"], "services");
    assert_eq!(write_entry["data_bytes"], secret.len() as u64);
    assert_eq!(write_entry["path"], target.to_string_lossy().as_ref());
    let denied_entry = entries
        .iter()
        .find(|e| e["method"] == "files.read")
        .expect("denial audited");
    assert_eq!(denied_entry["result"], "denied");
    assert_eq!(denied_entry["code"], "denied");

    // Redaction: neither the secret, its base64, nor any
    // token appears anywhere in the audit reply.
    let text = reply.to_string();
    assert!(!text.contains("TOPSECRET"));
    assert!(!text.contains(&rust_services::base64::encode(secret)));
    assert!(!text.contains("agent-token"));
    assert!(!text.contains("operator-token"));

    // audit:read:all = everyone's, hash chain verifies.
    let mut operator = Client::connect(&socket);
    assert_eq!(operator.hello("operator-token")["ok"], true);
    let reply = operator.request("audit.list", json!({"limit": 100}));
    assert_eq!(reply["ok"], true, "{reply}");
    let entries = reply["result"]["entries"].as_array().unwrap().clone();
    let principals: Vec<&str> = entries
        .iter()
        .filter_map(|e| e["principal"].as_str())
        .collect();
    assert!(principals.contains(&"agent:hello-nurse"));
    assert!(principals.contains(&"component:terminal"));
    assert!(principals.contains(&"operator@seat0"));
    assert_eq!(reply["result"]["dropped"], 0);
    assert!(
        rust_services::verify_chain(&entries),
        "audit hash chain must verify"
    );
    // Denials are first-class, including the audit.list denial.
    assert!(entries
        .iter()
        .any(|e| e["method"] == "audit.list" && e["result"] == "denied"));

    // limit + since_seq windows.
    let reply = operator.request("audit.list", json!({"limit": 2}));
    assert_eq!(reply["result"]["entries"].as_array().unwrap().len(), 2);
    let last_seq = entries.last().unwrap()["seq"].as_u64().unwrap();
    let reply = operator.request("audit.list", json!({"limit": 100, "since_seq": last_seq}));
    // Only entries after last_seq: operator's own audit.list calls
    // since then. All must have seq > last_seq.
    for entry in reply["result"]["entries"].as_array().unwrap() {
        assert!(entry["seq"].as_u64().unwrap() > last_seq);
    }
}

#[test]
fn audit_file_is_append_only_ndjson() {
    let dir = temp_dir("auditfile");
    let audit_path = dir.join("audit.ndjson");
    let socket = start_daemon_auth(Auth {
        config: Config::from_toml(
            "[[identities]]\nname = \"operator\"\nkind = \"human\"\n\
             token = \"operator-token\"\ngrants = [\"system:read\"]\n",
        )
        .unwrap(),
        audit_log: Some(audit_path.clone()),
        ..Auth::default()
    });
    let mut client = Client::connect(&socket);
    assert_eq!(client.hello("operator-token")["ok"], true);
    assert_eq!(client.request("system.info", json!({}))["ok"], true);
    let reply = client.request("process.run", json!({"argv": ["/bin/true"]}));
    assert_eq!(reply["error"]["code"], "denied");
    drop(client);

    let text = std::fs::read_to_string(&audit_path).unwrap();
    let entries: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(entries.len(), 3, "{text}");
    assert_eq!(entries[0]["method"], "hello");
    assert_eq!(entries[0]["principal"], "operator@seat0");
    assert_eq!(entries[1]["method"], "system.info");
    assert_eq!(entries[1]["result"], "ok");
    assert_eq!(entries[2]["method"], "process.run");
    assert_eq!(entries[2]["result"], "denied");
    assert_eq!(entries[2]["argv"], json!(["/bin/true"]));
    assert!(rust_services::verify_chain(&entries));
    assert!(!text.contains("operator-token"));
}

#[test]
fn describe_covers_all_methods_and_vocabulary() {
    let socket = start_daemon_auth(Auth {
        config: Config::from_toml(
            "[[identities]]\nname = \"nobody\"\nkind = \"agent\"\n\
             token = \"none-token\"\ngrants = []\n",
        )
        .unwrap(),
        dev_token: Some("dev-token".to_string()),
        ..Auth::default()
    });
    // No grants at all: describe still works (discovery).
    let mut nobody = Client::connect(&socket);
    assert_eq!(nobody.hello("none-token")["ok"], true);
    let reply = nobody.request("services.describe", json!({}));
    assert_eq!(reply["ok"], true, "{reply}");
    let catalogue = &reply["result"];
    assert_eq!(catalogue["protocol_version"], 1);
    let methods: Vec<String> = catalogue["methods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap().to_string())
        .collect();
    for expected in [
        "system.info",
        "files.list",
        "files.read",
        "files.write",
        "files.stat",
        "process.list",
        "process.run",
        "process.input",
        "process.resize",
        "process.kill",
        "seat.info",
        "identity.list",
        "identity.revoke",
        "audit.list",
        "grant.request",
        "grant.pending",
        "grant.decide",
        "grant.list",
        "grant.revoke",
        "services.describe",
    ] {
        assert!(methods.iter().any(|m| m == expected), "missing {expected}");
    }
    let grants: Vec<&str> = catalogue["grants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["grant"].as_str().unwrap())
        .collect();
    for expected in [
        "system:read",
        "files:read:<root>",
        "files:write:<root>",
        "process:list",
        "process:run",
        "seat:read",
        "shell:read",
        "shell:act",
        "shell:act:<component>",
        "shell:window",
        "agent:task",
        "agent:approve",
        "audit:read",
        "audit:read:all",
        "net:connect:<host>",
        "session:handoff",
    ] {
        assert!(grants.contains(&expected), "missing grant {expected}");
    }
    // Every grant carries a plain-words meaning (badges read
    // this), and error codes include expired/revoked.
    for grant in catalogue["grants"].as_array().unwrap() {
        assert!(!grant["meaning"].as_str().unwrap().is_empty());
    }
    let codes: Vec<&str> = catalogue["error_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"expired"));
    assert!(codes.contains(&"revoked"));
    assert!(codes.contains(&"rate_limited"));

    // Approval events are catalogued with their data shape.
    let events: Vec<&str> = catalogue["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    for expected in [
        "process.output",
        "process.exit",
        "grant.requested",
        "grant.decided",
    ] {
        assert!(events.contains(&expected), "missing event {expected}");
    }

    // Truthfulness: every described method actually
    // dispatches (empty params may be invalid, but never
    // "unknown method").
    let mut dev = Client::connect(&socket);
    let hello = dev.hello("dev-token");
    assert_eq!(hello["result"]["principal"], "dev@seat0");
    for method in &methods {
        let reply = dev.request(method, json!({}));
        let unknown = reply["ok"] == false
            && reply["error"]["code"] == "invalid"
            && reply["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("unknown method"));
        assert!(!unknown, "describe lists {method} but dispatch rejects it");
    }
}

// --- Stage A2: approval flow, hashed tokens, persistence ---

const APPROVAL_CONFIG: &str = "[[identities]]\nname = \"operator\"\nkind = \"human\"\n\
    token = \"operator-token\"\ngrants = [\"agent:approve\", \"audit:read:all\", \"system:read\"]\n\
    [[identities]]\nname = \"hello-nurse\"\nkind = \"agent\"\n\
    token = \"agent-token\"\ngrants = [\"audit:read\"]\n";

fn approval_clients(socket: &PathBuf) -> (Client, Client) {
    let mut operator = Client::connect(socket);
    assert_eq!(operator.hello("operator-token")["ok"], true);
    let mut agent = Client::connect(socket);
    assert_eq!(agent.hello("agent-token")["ok"], true);
    (operator, agent)
}

#[test]
fn approval_flow_narrowed_ttl_no_reconnect_then_expiry() {
    let socket = start_daemon(APPROVAL_CONFIG);
    let (mut operator, mut agent) = approval_clients(&socket);

    // No grant yet: visible denial.
    let reply = agent.request("process.run", json!({"argv": ["/bin/true"]}));
    assert_eq!(reply["error"]["code"], "denied");

    // Ask for more than will be granted, for an hour.
    let reply = agent.request(
        "grant.request",
        json!({"grants": ["process:run", "system:read"],
               "reason": "run the test suite", "ttl_secs": 3600}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["status"], "pending");
    let request_id = reply["result"]["request_id"].as_str().unwrap().to_string();

    // Approver is pushed the card; pending lists it too.
    let (event, _) = operator.wait_event("grant.requested");
    assert_eq!(event["data"]["request_id"], request_id);
    assert_eq!(event["data"]["principal"], "agent:hello-nurse");
    assert_eq!(event["data"]["reason"], "run the test suite");
    assert_eq!(event["data"]["ttl_secs"], 3600);
    let reply = operator.request("grant.pending", json!({}));
    let pending = reply["result"]["requests"].as_array().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["request_id"], request_id);

    // Approve narrowed: subset of grants, 2 seconds not 3600.
    let reply = operator.request(
        "grant.decide",
        json!({"request_id": request_id, "decision": "approve",
               "grants": ["process:run"], "ttl_secs": 2}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["decision"], "approve");
    assert_eq!(reply["result"]["grants"], json!(["process:run"]));
    let expires_at = reply["result"]["expires_at"].as_i64().unwrap();
    assert!(expires_at <= now_unix() + 2 && expires_at > now_unix());

    // Requester is pushed the decision.
    let (event, _) = agent.wait_event("grant.decided");
    assert_eq!(event["data"]["decision"], "approve");
    assert_eq!(event["data"]["grants"], json!(["process:run"]));
    assert_eq!(event["data"]["expires_at"], expires_at);

    // Live immediately on the existing connection: no
    // reconnect, and system:read was NOT granted.
    let reply = agent.request("process.run", json!({"argv": ["/bin/true"]}));
    assert_eq!(reply["ok"], true, "{reply}");
    let _ = agent.wait_event("process.exit");
    let reply = agent.request("system.info", json!({}));
    assert_eq!(reply["error"]["code"], "denied");

    // grant.list shows the approved grant with its expiry.
    let reply = agent.request("grant.list", json!({}));
    let grants = reply["result"]["grants"].as_array().unwrap();
    let approved: Vec<_> = grants
        .iter()
        .filter(|g| g["source"] == "approved")
        .collect();
    assert_eq!(approved.len(), 1);
    assert_eq!(approved[0]["grant"], "process:run");
    assert_eq!(approved[0]["expires_at"], expires_at);
    assert_eq!(approved[0]["approved_by"], "operator@seat0");

    // Expiry denies visibly, naming the re-request path.
    std::thread::sleep(Duration::from_millis(2300));
    let reply = agent.request("process.run", json!({"argv": ["/bin/true"]}));
    assert_eq!(reply["error"]["code"], "denied");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("grant.request"),
        "{reply}"
    );
    // And it no longer lists as live.
    let reply = agent.request("grant.list", json!({}));
    assert!(reply["result"]["grants"]
        .as_array()
        .unwrap()
        .iter()
        .all(|g| g["source"] == "config"));

    // Audit covers request, decide, and expiry.
    let reply = operator.request("audit.list", json!({"limit": 100}));
    let entries = reply["result"]["entries"].as_array().unwrap();
    assert!(entries.iter().any(|e| e["method"] == "grant.request"
        && e["principal"] == "agent:hello-nurse"
        && e["result"] == "ok"));
    assert!(entries.iter().any(|e| e["method"] == "grant.decide"
        && e["decision"] == "approve"
        && e["principal"] == "operator@seat0"));
    assert!(entries
        .iter()
        .any(|e| e["method"] == "grant.expired" && e["grant"] == "process:run"));
}

#[test]
fn once_grant_consumed_on_first_use() {
    let socket = start_daemon(APPROVAL_CONFIG);
    let (mut operator, mut agent) = approval_clients(&socket);

    let reply = agent.request(
        "grant.request",
        json!({"grants": ["process:run"], "reason": "one command", "ttl_secs": "once"}),
    );
    let request_id = reply["result"]["request_id"].as_str().unwrap().to_string();
    let _ = operator.wait_event("grant.requested");
    // Approver omits ttl: as requested (once).
    let reply = operator.request(
        "grant.decide",
        json!({"request_id": request_id, "decision": "approve"}),
    );
    assert_eq!(reply["result"]["uses_left"], 1);
    assert!(reply["result"]["expires_at"].is_null());
    let (event, _) = agent.wait_event("grant.decided");
    assert_eq!(event["data"]["uses_left"], 1);

    let reply = agent.request("process.run", json!({"argv": ["/bin/true"]}));
    assert_eq!(reply["ok"], true, "{reply}");
    let _ = agent.wait_event("process.exit");

    // Spent: second use denied, nothing live listed.
    let reply = agent.request("process.run", json!({"argv": ["/bin/true"]}));
    assert_eq!(reply["error"]["code"], "denied");
    let reply = agent.request("grant.list", json!({}));
    assert!(reply["result"]["grants"]
        .as_array()
        .unwrap()
        .iter()
        .all(|g| g["source"] == "config"));
}

#[test]
fn self_approval_refused_and_non_approver_denied() {
    let config = "[[identities]]\nname = \"operator\"\nkind = \"human\"\n\
        token = \"operator-token\"\ngrants = [\"agent:approve\"]\n\
        [[identities]]\nname = \"bossy\"\nkind = \"agent\"\n\
        token = \"bossy-token\"\ngrants = [\"agent:approve\"]\n\
        [[identities]]\nname = \"plain\"\nkind = \"agent\"\n\
        token = \"plain-token\"\ngrants = []\n";
    let socket = start_daemon(config);
    let mut operator = Client::connect(&socket);
    assert_eq!(operator.hello("operator-token")["ok"], true);
    let mut bossy = Client::connect(&socket);
    assert_eq!(bossy.hello("bossy-token")["ok"], true);
    let mut plain = Client::connect(&socket);
    assert_eq!(plain.hello("plain-token")["ok"], true);

    let reply = bossy.request(
        "grant.request",
        json!({"grants": ["process:run"], "reason": "trust me"}),
    );
    let request_id = reply["result"]["request_id"].as_str().unwrap().to_string();

    // Even holding agent:approve, deciding your own request
    // is refused — every decision, not just approve.
    for decision in ["approve", "deny", "never"] {
        let reply = bossy.request(
            "grant.decide",
            json!({"request_id": request_id, "decision": decision}),
        );
        assert_eq!(reply["error"]["code"], "denied", "{decision}: {reply}");
    }
    // No agent:approve at all: denied, and pending is gated.
    let reply = plain.request(
        "grant.decide",
        json!({"request_id": request_id, "decision": "approve"}),
    );
    assert_eq!(reply["error"]["code"], "denied");
    let reply = plain.request("grant.pending", json!({}));
    assert_eq!(reply["error"]["code"], "denied");

    // Still pending for a real approver, who can decide it.
    let reply = operator.request("grant.pending", json!({}));
    assert_eq!(reply["result"]["requests"].as_array().unwrap().len(), 1);
    let reply = operator.request(
        "grant.decide",
        json!({"request_id": request_id, "decision": "deny"}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let (event, _) = bossy.wait_event("grant.decided");
    assert_eq!(event["data"]["decision"], "deny");
    assert_eq!(event["data"]["grants"], json!([]));
}

#[test]
fn superset_approval_invalid_narrowed_root_ok() {
    let dir = temp_dir("attenuate");
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("note.txt"), "hi").unwrap();
    let socket = start_daemon(APPROVAL_CONFIG);
    let (mut operator, mut agent) = approval_clients(&socket);

    let reply = agent.request(
        "grant.request",
        json!({"grants": [format!("files:read:{}", dir.display())],
               "reason": "read the notes"}),
    );
    let request_id = reply["result"]["request_id"].as_str().unwrap().to_string();
    let _ = operator.wait_event("grant.requested");

    // Wider root than requested: invalid, request survives.
    let reply = operator.request(
        "grant.decide",
        json!({"request_id": request_id, "decision": "approve",
               "grants": ["files:read:/"]}),
    );
    assert_eq!(reply["error"]["code"], "invalid", "{reply}");
    // A grant never requested: invalid.
    let reply = operator.request(
        "grant.decide",
        json!({"request_id": request_id, "decision": "approve",
               "grants": ["process:run"]}),
    );
    assert_eq!(reply["error"]["code"], "invalid");
    // Write where read was asked: invalid.
    let reply = operator.request(
        "grant.decide",
        json!({"request_id": request_id, "decision": "approve",
               "grants": [format!("files:write:{}", dir.display())]}),
    );
    assert_eq!(reply["error"]["code"], "invalid");

    // Narrowed to the subdirectory: approved, and confined.
    let reply = operator.request(
        "grant.decide",
        json!({"request_id": request_id, "decision": "approve",
               "grants": [format!("files:read:{}", sub.display())]}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let _ = agent.wait_event("grant.decided");
    let reply = agent.request(
        "files.read",
        json!({"path": sub.join("note.txt").to_string_lossy()}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let reply = agent.request("files.list", json!({"path": dir.to_string_lossy()}));
    assert_eq!(reply["error"]["code"], "denied");
}

#[test]
fn deny_then_identical_rerequest_rate_limited() {
    let socket = start_daemon(APPROVAL_CONFIG);
    let (mut operator, mut agent) = approval_clients(&socket);

    let reply = agent.request(
        "grant.request",
        json!({"grants": ["process:run"], "reason": "please"}),
    );
    let request_id = reply["result"]["request_id"].as_str().unwrap().to_string();
    let _ = operator.wait_event("grant.requested");
    let reply = operator.request(
        "grant.decide",
        json!({"request_id": request_id, "decision": "deny"}),
    );
    assert_eq!(reply["ok"], true);
    let (event, _) = agent.wait_event("grant.decided");
    assert_eq!(event["data"]["decision"], "deny");

    // Identical re-ask immediately: rate_limited, audited.
    let reply = agent.request(
        "grant.request",
        json!({"grants": ["process:run"], "reason": "please please"}),
    );
    assert_eq!(reply["error"]["code"], "rate_limited", "{reply}");

    // A different ask is not rate-limited.
    let reply = agent.request(
        "grant.request",
        json!({"grants": ["system:read"], "reason": "just looking"}),
    );
    assert_eq!(reply["result"]["status"], "pending", "{reply}");

    let reply = operator.request("audit.list", json!({"limit": 100}));
    let entries = reply["result"]["entries"].as_array().unwrap();
    assert!(entries
        .iter()
        .any(|e| e["method"] == "grant.request" && e["code"] == "rate_limited"));
    assert!(entries
        .iter()
        .any(|e| e["method"] == "grant.decide" && e["decision"] == "deny"));
}

#[test]
fn never_creates_standing_denial() {
    let socket = start_daemon(APPROVAL_CONFIG);
    let (mut operator, mut agent) = approval_clients(&socket);

    let reply = agent.request(
        "grant.request",
        json!({"grants": ["process:run"], "reason": "please"}),
    );
    let request_id = reply["result"]["request_id"].as_str().unwrap().to_string();
    let _ = operator.wait_event("grant.requested");
    let reply = operator.request(
        "grant.decide",
        json!({"request_id": request_id, "decision": "never"}),
    );
    assert_eq!(reply["ok"], true);
    let (event, _) = agent.wait_event("grant.decided");
    assert_eq!(event["data"]["decision"], "never");

    // Identical re-request: auto-denied immediately, no
    // card, nothing pending.
    let reply = agent.request(
        "grant.request",
        json!({"grants": ["process:run"], "reason": "asking again"}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["status"], "denied");
    assert_eq!(reply["result"]["decision"], "never");
    let reply = operator.request("grant.pending", json!({}));
    assert_eq!(reply["result"]["requests"].as_array().unwrap().len(), 0);

    // A different grant set is a fresh question.
    let reply = agent.request(
        "grant.request",
        json!({"grants": ["process:list"], "reason": "just looking"}),
    );
    assert_eq!(reply["result"]["status"], "pending");

    let reply = operator.request("audit.list", json!({"limit": 100}));
    let entries = reply["result"]["entries"].as_array().unwrap();
    assert!(entries
        .iter()
        .any(|e| e["method"] == "grant.never" && e["auto_denied"] == true));
    assert!(entries
        .iter()
        .any(|e| e["method"] == "grant.decide" && e["decision"] == "never"));
}

#[test]
fn pending_request_times_out() {
    let socket = start_daemon_auth(Auth {
        config: Config::from_toml(APPROVAL_CONFIG).unwrap(),
        grant_pending_timeout_secs: Some(1),
        ..Auth::default()
    });
    let (mut operator, mut agent) = approval_clients(&socket);

    let reply = agent.request(
        "grant.request",
        json!({"grants": ["process:run"], "reason": "anyone there?"}),
    );
    assert_eq!(reply["result"]["status"], "pending");
    let request_id = reply["result"]["request_id"].as_str().unwrap().to_string();

    // Nobody decides: timeout decision is pushed + audited.
    let (event, _) = agent.wait_event("grant.decided");
    assert_eq!(event["data"]["request_id"], request_id);
    assert_eq!(event["data"]["decision"], "timeout");
    let reply = operator.request("grant.pending", json!({}));
    assert_eq!(reply["result"]["requests"].as_array().unwrap().len(), 0);

    // Deciding a timed-out request: not_found, no resurrection.
    let reply = operator.request(
        "grant.decide",
        json!({"request_id": request_id, "decision": "approve"}),
    );
    assert_eq!(reply["error"]["code"], "not_found");

    // Timeout is not a denial: re-asking is not rate-limited.
    let reply = agent.request(
        "grant.request",
        json!({"grants": ["process:run"], "reason": "trying again"}),
    );
    assert_eq!(reply["result"]["status"], "pending", "{reply}");

    let reply = operator.request("audit.list", json!({"limit": 100}));
    let entries = reply["result"]["entries"].as_array().unwrap();
    assert!(entries
        .iter()
        .any(|e| e["method"] == "grant.timeout" && e["request_id"] == request_id));
}

#[test]
fn grant_list_gating_and_grant_revoke() {
    let socket = start_daemon(APPROVAL_CONFIG);
    let (mut operator, mut agent) = approval_clients(&socket);
    let mut other = Client::connect(&socket);
    // Second agent connection as the same principal would
    // share grants; use operator-token holder as "other" is
    // wrong, so check gating from the agent side instead:
    // agent listing operator's grants needs agent:approve.
    assert_eq!(other.hello("agent-token")["ok"], true);

    // Approve system:read for the session.
    let reply = agent.request(
        "grant.request",
        json!({"grants": ["system:read"], "reason": "dashboard"}),
    );
    let request_id = reply["result"]["request_id"].as_str().unwrap().to_string();
    let _ = operator.wait_event("grant.requested");
    assert_eq!(
        operator.request(
            "grant.decide",
            json!({"request_id": request_id, "decision": "approve"}),
        )["ok"],
        true
    );
    let _ = agent.wait_event("grant.decided");
    assert_eq!(agent.request("system.info", json!({}))["ok"], true);

    // Own list: config + approved, sources labelled.
    let reply = agent.request("grant.list", json!({}));
    let grants = reply["result"]["grants"].as_array().unwrap();
    assert!(grants
        .iter()
        .any(|g| g["grant"] == "audit:read" && g["source"] == "config"));
    assert!(grants.iter().any(|g| g["grant"] == "system:read"
        && g["source"] == "approved"
        && g["expires_at"].is_null()
        && g["uses_left"].is_null()));

    // Someone else's list without agent:approve: denied.
    // With it (operator): fine.
    let reply = agent.request("grant.list", json!({"principal": "operator@seat0"}));
    assert_eq!(reply["error"]["code"], "denied");
    let reply = operator.request("grant.list", json!({"principal": "agent:hello-nurse"}));
    assert_eq!(reply["ok"], true, "{reply}");
    let reply = operator.request("grant.list", json!({"principal": "agent:nobody"}));
    assert_eq!(reply["error"]["code"], "not_found");

    // Config grants are not grant-revocable; approved are.
    let reply = operator.request(
        "grant.revoke",
        json!({"principal": "agent:hello-nurse", "grant": "audit:read"}),
    );
    assert_eq!(reply["error"]["code"], "invalid", "{reply}");
    let reply = operator.request(
        "grant.revoke",
        json!({"principal": "agent:hello-nurse", "grant": "seat:read"}),
    );
    assert_eq!(reply["error"]["code"], "not_found");
    let reply = agent.request(
        "grant.revoke",
        json!({"principal": "agent:hello-nurse", "grant": "system:read"}),
    );
    assert_eq!(reply["error"]["code"], "denied");

    let reply = operator.request(
        "grant.revoke",
        json!({"principal": "agent:hello-nurse", "grant": "system:read"}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["removed"], 1);

    // Gone immediately on the existing connection.
    let reply = agent.request("system.info", json!({}));
    assert_eq!(reply["error"]["code"], "denied");

    let reply = operator.request("audit.list", json!({"limit": 100}));
    let entries = reply["result"]["entries"].as_array().unwrap();
    assert!(entries.iter().any(|e| e["method"] == "grant.revoke"
        && e["target"] == "agent:hello-nurse"
        && e["grant"] == "system:read"
        && e["result"] == "ok"));
}

#[test]
fn hashed_token_hello_and_plaintext_compat() {
    let hash = rust_services::sha256::hex(&rust_services::sha256::sha256(b"operator-secret"));
    let config = format!(
        "[[identities]]\nname = \"operator\"\nkind = \"human\"\n\
         token_sha256 = \"{hash}\"\ngrants = [\"system:read\"]\n\
         [[identities]]\nname = \"legacy-agent\"\nkind = \"agent\"\n\
         token = \"plain-token\"\ngrants = [\"system:read\"]\n"
    );
    let socket = start_daemon(&config);

    // Correct token against the hash: in.
    let mut operator = Client::connect(&socket);
    let hello = operator.hello("operator-secret");
    assert_eq!(hello["ok"], true, "{hello}");
    assert_eq!(hello["result"]["principal"], "operator@seat0");
    assert_eq!(operator.request("system.info", json!({}))["ok"], true);

    // The hash itself is not a credential.
    let mut impostor = Client::connect(&socket);
    let hello = impostor.hello(&hash);
    assert_eq!(hello["error"]["code"], "denied");
    assert!(impostor.recv().is_none());

    // Wrong token: denied + closed, same as always.
    let mut wrong = Client::connect(&socket);
    let hello = wrong.hello("operator-secre");
    assert_eq!(hello["error"]["code"], "denied");
    assert!(wrong.recv().is_none());

    // Plaintext config still works (with startup warning).
    let mut plain = Client::connect(&socket);
    assert_eq!(plain.hello("plain-token")["ok"], true);
}

#[test]
fn state_file_persistence_across_restart() {
    let dir = temp_dir("state");
    let state_path = dir.join("state.ndjson");
    let config = "[[identities]]\nname = \"operator\"\nkind = \"human\"\n\
        token = \"operator-token\"\ngrants = [\"agent:approve\", \"audit:read:all\"]\n\
        [[identities]]\nname = \"gone\"\nkind = \"agent\"\n\
        token = \"gone-token\"\ngrants = [\"system:read\"]\n\
        [[identities]]\nname = \"noisy\"\nkind = \"agent\"\n\
        token = \"noisy-token\"\ngrants = []\n\
        [[identities]]\nname = \"temp\"\nkind = \"agent\"\n\
        token = \"temp-token\"\ngrants = []\n";
    let make_auth = || Auth {
        config: Config::from_toml(config).unwrap(),
        state_file: Some(state_path.clone()),
        ..Auth::default()
    };

    // First daemon lifetime: revoke one identity, "never"
    // another's request, approve+revoke a third's grant.
    let socket = start_daemon_auth(make_auth());
    let mut operator = Client::connect(&socket);
    assert_eq!(operator.hello("operator-token")["ok"], true);

    let mut gone = Client::connect(&socket);
    assert_eq!(gone.hello("gone-token")["ok"], true);
    let reply = operator.request("identity.revoke", json!({"principal": "agent:gone"}));
    assert_eq!(reply["ok"], true, "{reply}");

    let mut noisy = Client::connect(&socket);
    assert_eq!(noisy.hello("noisy-token")["ok"], true);
    let reply = noisy.request(
        "grant.request",
        json!({"grants": ["process:run"], "reason": "please"}),
    );
    let request_id = reply["result"]["request_id"].as_str().unwrap().to_string();
    let _ = operator.wait_event("grant.requested");
    assert_eq!(
        operator.request(
            "grant.decide",
            json!({"request_id": request_id, "decision": "never"}),
        )["ok"],
        true
    );
    let _ = noisy.wait_event("grant.decided");

    let mut temp = Client::connect(&socket);
    assert_eq!(temp.hello("temp-token")["ok"], true);
    let reply = temp.request(
        "grant.request",
        json!({"grants": ["system:read"], "reason": "dashboard"}),
    );
    let request_id = reply["result"]["request_id"].as_str().unwrap().to_string();
    let _ = operator.wait_event("grant.requested");
    assert_eq!(
        operator.request(
            "grant.decide",
            json!({"request_id": request_id, "decision": "approve"}),
        )["ok"],
        true
    );
    let _ = temp.wait_event("grant.decided");
    assert_eq!(temp.request("system.info", json!({}))["ok"], true);
    assert_eq!(
        operator.request(
            "grant.revoke",
            json!({"principal": "agent:temp", "grant": "system:read"}),
        )["ok"],
        true
    );
    drop(operator);
    drop(gone);
    drop(noisy);
    drop(temp);

    // State file holds all three record kinds.
    let text = std::fs::read_to_string(&state_path).unwrap();
    assert!(text.contains("\"identity_revoke\""), "{text}");
    assert!(text.contains("\"standing_denial\""), "{text}");
    assert!(text.contains("\"grant_revoke\""), "{text}");

    // Second daemon lifetime, same config + state file:
    // restart does not un-revoke anything.
    let socket = start_daemon_auth(make_auth());
    let mut gone = Client::connect(&socket);
    let hello = gone.hello("gone-token");
    assert_eq!(hello["error"]["code"], "revoked", "{hello}");
    assert!(gone.recv().is_none());

    let mut noisy = Client::connect(&socket);
    assert_eq!(noisy.hello("noisy-token")["ok"], true);
    let reply = noisy.request(
        "grant.request",
        json!({"grants": ["process:run"], "reason": "asking again"}),
    );
    assert_eq!(reply["result"]["status"], "denied", "{reply}");
    assert_eq!(reply["result"]["decision"], "never");

    // Approved grants are session-scoped: temp's approval
    // did not survive, and the revocation is on record.
    let mut temp = Client::connect(&socket);
    assert_eq!(temp.hello("temp-token")["ok"], true);
    let reply = temp.request("system.info", json!({}));
    assert_eq!(reply["error"]["code"], "denied");
    let reply = temp.request("grant.list", json!({}));
    assert_eq!(reply["result"]["revoked_grants"], json!(["system:read"]));
    assert!(reply["result"]["grants"]
        .as_array()
        .unwrap()
        .iter()
        .all(|g| g["source"] == "config"));

    // No state writes were dropped along the way.
    let mut operator = Client::connect(&socket);
    assert_eq!(operator.hello("operator-token")["ok"], true);
    let reply = operator.request("audit.list", json!({"limit": 5}));
    assert_eq!(reply["result"]["state_write_dropped"], 0);
}
