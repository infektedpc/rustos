//! Host seam tests: fake live runtime over the framed socket,
//! seat input forwarding with exact messages, timer ticks, and
//! the legacy adapter against a fake scripted runtime (token on
//! fd 3, frame PPM + scene JSON intake, mock present).

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

use rust_shell_host::config::HostConfig;
use rust_shell_host::host::{hello_message, run_legacy_and_present, start_host};
use rust_shell_host::protocol::{read_message, write_message, SeatEvent};
use rust_shell_host::scanout::MockScanout;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "rust-shell-host-test-{}-{tag}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn live_fake_runtime_frame_input_and_tick() {
    let dir = temp_dir("live");
    let config = HostConfig {
        width: 64,
        height: 64,
        runtime_socket: dir.join("runtime.sock"),
        input_socket: dir.join("input.sock"),
        tick_ms: 20,
        ppm_out: Some(dir.join("presented.ppm")),
        ..HostConfig::default()
    };
    let handle = start_host(&config, Box::new(MockScanout::new(config.ppm_out.clone()))).unwrap();

    // Fake runtime connects, says hello, sends one frame.
    let mut runtime = UnixStream::connect(&handle.runtime_socket).unwrap();
    runtime
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write_message(&mut runtime, &hello_message(64, 64, Some("terminal")), &[]).unwrap();
    let rgba = [46, 46, 46, 255].repeat(64 * 64);
    write_message(
        &mut runtime,
        &json!({
            "v": 1, "type": "frame", "seq": 9, "width": 64, "height": 64,
            "cursor_name": "pointer", "cursor_x": 10, "cursor_y": 10,
            "focused": "terminal", "format": "rgba8",
        }),
        &rgba,
    )
    .unwrap();

    // Seat input: pointer + key (routed to focused) + type.
    let mut input = UnixStream::connect(&handle.input_socket).unwrap();
    for line in [
        r#"{"type":"pointer","kind":"down","x":30,"y":40}"#,
        r#"{"type":"pointer","kind":"move","x":50,"y":60}"#,
        r#"{"type":"pointer","kind":"up","x":50,"y":60}"#,
        r#"{"type":"key","key":"Enter"}"#,
        r#"{"type":"type","text":"echo hi"}"#,
    ] {
        writeln!(input, "{line}").unwrap();
    }
    input.flush().unwrap();

    // Runtime receives exact forwarded messages (ticks may
    // interleave; collect non-tick messages, require a tick too).
    let mut messages: Vec<Value> = Vec::new();
    let mut saw_tick = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while messages.len() < 5 || !saw_tick {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out: {messages:?}"
        );
        let (header, payload) = read_message(&mut runtime).unwrap().unwrap();
        assert!(payload.is_empty());
        if header["type"] == "tick" {
            assert_eq!(header["advance_ms"], 20);
            saw_tick = true;
        } else {
            messages.push(header);
        }
    }
    assert_eq!(
        messages[0],
        json!({"v":1,"type":"input","event":"pointer","kind":"down","x":30,"y":40,"payload_len":0})
    );
    assert_eq!(messages[1]["kind"], "move");
    assert_eq!(messages[2]["kind"], "up");
    assert_eq!(messages[3]["event"], "dispatch");
    assert_eq!(messages[3]["component"], "terminal");
    assert_eq!(messages[3]["dispatch_event"], "key");
    assert_eq!(messages[3]["payload"], json!({"key": "Enter"}));
    assert_eq!(messages[4]["dispatch_event"], "input");
    assert_eq!(messages[4]["payload"], json!({"text": "echo hi"}));

    // Frame was presented (mock PPM written, cursor composited:
    // pointer sprite paints non-background pixels near 10,10).
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let presented = handle.core.lock().unwrap().frames_presented;
        if presented >= 1 {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let ppm = std::fs::read(dir.join("presented.ppm")).unwrap();
    let frame = rust_shell_host::FrameBuffer::from_ppm(&ppm, 9, "pointer", 10, 10).unwrap();
    assert_ne!(
        frame.pixel(11, 12),
        [46, 46, 46, 255],
        "cursor sprite painted"
    );
    assert_eq!(frame.pixel(63, 63), [46, 46, 46, 255]);
    handle.stop();
}

#[test]
fn legacy_adapter_fake_runtime_token_on_fd() {
    let dir = temp_dir("legacy");
    let root = dir.join("root");
    std::fs::create_dir_all(&root).unwrap();
    let token_file = dir.join("token");
    std::fs::write(&token_file, "legacy-secret\n").unwrap();

    // Fake scripted runtime: records argv + fd-3 token, writes
    // frame0/frame1 PPM + scene JSON like the real runtime.
    let script = dir.join("fake-runtime.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
printf '%s\n' "$@" > "$FAKE_RECORD/argv.txt"
cat <&3 > "$FAKE_RECORD/token.txt"
out=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--out" ]; then out="$arg"; fi
  prev="$arg"
done
printf 'P6\n16 16\n255\n' > "$out.frame0.ppm"
i=0; while [ $i -lt 768 ]; do printf '\056\056\056' >> "$out.frame0.ppm"; i=$((i+3)); done
printf '{"viewport":[16,16],"cursor":"text","focused":"terminal","components":[]}' > "$out.frame0.scene.json"
printf 'P6\n16 16\n255\n' > "$out.frame1.ppm"
i=0; while [ $i -lt 768 ]; do printf '\076\076\076' >> "$out.frame1.ppm"; i=$((i+3)); done
printf '{"viewport":[16,16],"cursor":"text","focused":"terminal","components":[]}' > "$out.frame1.scene.json"
echo "frame 1 scene=$out.frame1.scene.json ppm=$out.frame1.ppm"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("FAKE_RECORD", &dir);

    let config = HostConfig {
        width: 16,
        height: 16,
        services_socket: dir.join("svc.sock"),
        runtime_bin: Some(script),
        shell_dir: Some(dir.join("shell")),
        frame_prefix: dir.join("frame"),
        roots: vec![root],
        token_file: Some(token_file),
        ..HostConfig::default()
    };
    let events = vec![
        SeatEvent::Pointer {
            kind: "down".to_string(),
            x: 5,
            y: 5,
        },
        SeatEvent::Tick { advance_ms: 1000 },
    ];
    let (outcome, core) =
        run_legacy_and_present(&config, &events, Box::new(MockScanout::new(None))).unwrap();
    assert_eq!(outcome.frame.seq, 1, "highest frame wins");
    assert_eq!(outcome.frame.cursor_name, "text");
    assert_eq!((outcome.frame.cursor_x, outcome.frame.cursor_y), (5, 5));
    assert_eq!(core.frames_presented, 1);

    let argv = std::fs::read_to_string(dir.join("argv.txt")).unwrap();
    assert!(argv.contains("--token-fd\n3"), "{argv}");
    assert!(argv.contains("pointer:down:5,5"), "{argv}");
    assert!(argv.contains("advance:1000"), "{argv}");
    assert!(!argv.contains("legacy-secret"), "token leaked to argv");
    let token = std::fs::read_to_string(dir.join("token.txt")).unwrap();
    assert_eq!(token.trim(), "legacy-secret");
}

#[test]
fn example_configs_parse() {
    let host_toml = include_str!("../examples/host.toml");
    let config = HostConfig::from_toml(host_toml).unwrap();
    assert_eq!(config.scanout, "mock");
    assert_eq!(config.roots.len(), 1);

    // Draft manifest is valid TOML with the expected services.
    let draft: toml::Value =
        toml::from_str(include_str!("../examples/rustos-services-draft.toml")).unwrap();
    let services = draft["service"].as_array().unwrap();
    let names: Vec<&str> = services
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["seat-manager", "rust-services", "shell-host"]);
}
