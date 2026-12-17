//! The slice-1 services: system, files, process list, seat.
//!
//! Every function takes the connection's [`Capabilities`] and
//! checks its own grant first — denial is a clean `denied`
//! error, and no service touches the system before the check.
//! (`process.run` lives in the server module: it needs the
//! connection's writer to stream output events.)

use std::fs;
use std::io::Read;
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};

use crate::base64;
use crate::caps::Capabilities;
use crate::protocol::SvcError;

/// Default `files.read` cap (256 KiB) and the hard ceiling a
/// client may ask for (4 MiB; base64 inflates it by a third and
/// the reply still fits a sane line).
pub const DEFAULT_READ_CAP: u64 = 256 * 1024;
pub const MAX_READ_CAP: u64 = 4 * 1024 * 1024;
/// Largest accepted `files.write` payload after base64 decoding.
pub const MAX_WRITE_BYTES: usize = 4 * 1024 * 1024;

fn param_str<'a>(params: &'a Value, name: &str) -> Result<&'a str, SvcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| SvcError::invalid(format!("missing string param {name:?}")))
}

fn read_trimmed(path: &str) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// `system.info` — hostname, kernel, uptime, memory, CPU count,
/// all read live from /proc. Missing sources degrade to null/0,
/// never to an error: a partial answer beats no answer.
pub fn system_info(caps: &Capabilities) -> Result<Value, SvcError> {
    if !caps.system_read() {
        return Err(SvcError::denied("system.info needs the system:read grant"));
    }
    let uptime = read_trimmed("/proc/uptime")
        .and_then(|s| s.split_whitespace().next().map(str::to_string))
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let (mem_total, mem_available) = memory_bytes();
    Ok(json!({
        "hostname": read_trimmed("/proc/sys/kernel/hostname"),
        "kernel": read_trimmed("/proc/sys/kernel/osrelease"),
        "uptime_seconds": uptime,
        "memory_total_bytes": mem_total,
        "memory_available_bytes": mem_available,
        "cpu_count": cpu_count(),
    }))
}

fn memory_bytes() -> (u64, u64) {
    let mut total = 0u64;
    let mut available = 0u64;
    if let Ok(meminfo) = fs::read_to_string("/proc/meminfo") {
        for line in meminfo.lines() {
            let mut parts = line.split_whitespace();
            let (Some(key), Some(value)) = (parts.next(), parts.next()) else {
                continue;
            };
            let kib: u64 = value.parse().unwrap_or(0);
            match key {
                "MemTotal:" => total = kib * 1024,
                "MemAvailable:" => available = kib * 1024,
                _ => {}
            }
        }
    }
    (total, available)
}

fn cpu_count() -> u64 {
    if let Ok(n) = std::thread::available_parallelism() {
        return n.get() as u64;
    }
    fs::read_to_string("/proc/cpuinfo")
        .map(|s| s.lines().filter(|l| l.starts_with("processor")).count() as u64)
        .unwrap_or(0)
}

/// `files.list {path}` — entries sorted by name.
pub fn files_list(caps: &Capabilities, params: &Value) -> Result<Value, SvcError> {
    let path = caps.confine_read(param_str(params, "path")?)?;
    let mut entries = Vec::new();
    let read_dir = fs::read_dir(&path)
        .map_err(|e| SvcError::internal(format!("cannot list {}: {e}", path.display())))?;
    for entry in read_dir {
        let entry =
            entry.map_err(|e| SvcError::internal(format!("cannot read directory entry: {e}")))?;
        let meta = entry.metadata().ok();
        entries.push(json!({
            "name": entry.file_name().to_string_lossy(),
            "kind": kind_of(&entry),
            "size": meta.as_ref().map(|m| m.len()),
            "modified_unix": meta.as_ref().and_then(modified_unix),
        }));
    }
    entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(json!({"path": path.display().to_string(), "entries": entries}))
}

fn kind_of(entry: &fs::DirEntry) -> &'static str {
    match entry.file_type() {
        Ok(t) if t.is_dir() => "dir",
        Ok(t) if t.is_symlink() => "symlink",
        Ok(t) if t.is_file() => "file",
        _ => "other",
    }
}

fn modified_unix(meta: &fs::Metadata) -> Option<i64> {
    let modified = meta.modified().ok()?;
    match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => Some(d.as_secs() as i64),
        Err(e) => Some(-(e.duration().as_secs() as i64)),
    }
}

/// `files.stat {path}`.
pub fn files_stat(caps: &Capabilities, params: &Value) -> Result<Value, SvcError> {
    let path = caps.confine_read(param_str(params, "path")?)?;
    let meta = fs::metadata(&path)
        .map_err(|e| SvcError::internal(format!("cannot stat {}: {e}", path.display())))?;
    let kind = if meta.is_dir() {
        "dir"
    } else if meta.is_file() {
        "file"
    } else {
        "other"
    };
    Ok(json!({
        "path": path.display().to_string(),
        "kind": kind,
        "size": meta.len(),
        "modified_unix": modified_unix(&meta),
        "readonly": meta.permissions().readonly(),
    }))
}

/// `files.read {path, max_bytes?}` — base64 data, total size, and
/// whether the cap truncated it.
pub fn files_read(caps: &Capabilities, params: &Value) -> Result<Value, SvcError> {
    let path = caps.confine_read(param_str(params, "path")?)?;
    let cap = params
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_READ_CAP)
        .min(MAX_READ_CAP);
    let meta = fs::metadata(&path)
        .map_err(|e| SvcError::internal(format!("cannot stat {}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(SvcError::invalid(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut file = fs::File::open(&path)
        .map_err(|e| SvcError::internal(format!("cannot open {}: {e}", path.display())))?;
    let mut data = Vec::new();
    file.by_ref()
        .take(cap)
        .read_to_end(&mut data)
        .map_err(|e| SvcError::internal(format!("cannot read {}: {e}", path.display())))?;
    Ok(json!({
        "path": path.display().to_string(),
        "size": meta.len(),
        "truncated": (data.len() as u64) < meta.len(),
        "data_base64": base64::encode(&data),
    }))
}

/// `files.write {path, data_base64}` — creates or truncates.
/// Parent directories are not created; the parent must exist and
/// sit under a `files:write` root.
pub fn files_write(caps: &Capabilities, params: &Value) -> Result<Value, SvcError> {
    let path = caps.confine_write(param_str(params, "path")?)?;
    let data = base64::decode(param_str(params, "data_base64")?)
        .map_err(|e| SvcError::invalid(format!("data_base64: {e}")))?;
    if data.len() > MAX_WRITE_BYTES {
        return Err(SvcError::too_large(format!(
            "write payload is {} bytes; the cap is {MAX_WRITE_BYTES}",
            data.len()
        )));
    }
    fs::write(&path, &data)
        .map_err(|e| SvcError::internal(format!("cannot write {}: {e}", path.display())))?;
    Ok(json!({"path": path.display().to_string(), "bytes_written": data.len()}))
}

/// `process.list` — pid, name, state, ppid from /proc, sorted by
/// pid. Processes that vanish mid-scan are skipped.
pub fn process_list(caps: &Capabilities) -> Result<Value, SvcError> {
    if !caps.process_list() {
        return Err(SvcError::denied(
            "process.list needs the process:list grant",
        ));
    }
    let mut processes = Vec::new();
    let read_dir =
        fs::read_dir("/proc").map_err(|e| SvcError::internal(format!("cannot read /proc: {e}")))?;
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<u64>() else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // stat: pid (comm) state ppid ... — comm may contain
        // spaces and parentheses, so split at the LAST ')'.
        let Some(open) = stat.find('(') else { continue };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let comm = &stat[open + 1..close];
        let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        let state = rest.first().copied().unwrap_or("?");
        let ppid: u64 = rest.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        processes.push(json!({
            "pid": pid,
            "name": comm,
            "state": state,
            "ppid": ppid,
        }));
    }
    processes.sort_by_key(|p| p["pid"].as_u64().unwrap_or(0));
    Ok(json!({"processes": processes}))
}

/// `seat.info` — an honest read-only snapshot: DRM cards and
/// connectors from /sys/class/drm, input device names from
/// /proc/bus/input/devices. Missing sources degrade to empty
/// lists. No fake data, ever.
pub fn seat_info(caps: &Capabilities) -> Result<Value, SvcError> {
    if !caps.seat_read() {
        return Err(SvcError::denied("seat.info needs the seat:read grant"));
    }
    let mut cards = Vec::new();
    let mut connectors = Vec::new();
    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_card_name(&name) {
                cards.push(name);
            } else if name.starts_with("card") && name.contains('-') {
                let status = read_trimmed(&entry.path().join("status").to_string_lossy());
                connectors.push(json!({"name": name, "status": status}));
            }
        }
    }
    cards.sort();
    connectors.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));

    let mut inputs = Vec::new();
    if let Ok(devices) = fs::read_to_string("/proc/bus/input/devices") {
        for line in devices.lines() {
            if let Some(rest) = line.strip_prefix("N: Name=") {
                inputs.push(rest.trim().trim_matches('"').to_string());
            }
        }
    }

    Ok(json!({
        "drm_cards": cards,
        "drm_connectors": connectors,
        "input_devices": inputs,
    }))
}

/// `card0`, `card1`, ... but not `card0-HDMI-A-1` (a connector).
fn is_card_name(name: &str) -> bool {
    name.strip_prefix("card")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_name_classification() {
        assert!(is_card_name("card0"));
        assert!(is_card_name("card12"));
        assert!(!is_card_name("card0-HDMI-A-1"));
        assert!(!is_card_name("renderD128"));
        assert!(!is_card_name("card"));
    }

    #[test]
    fn system_info_denied_without_grant() {
        let caps = Capabilities::default();
        assert_eq!(system_info(&caps).unwrap_err().code, "denied");
        assert_eq!(process_list(&caps).unwrap_err().code, "denied");
        assert_eq!(seat_info(&caps).unwrap_err().code, "denied");
    }

    #[test]
    fn system_info_shape() {
        let caps = Capabilities::all();
        let info = system_info(&caps).unwrap();
        assert!(info["hostname"].is_string() || info["hostname"].is_null());
        assert!(info["uptime_seconds"].as_f64().unwrap() >= 0.0);
        assert!(info["cpu_count"].as_u64().unwrap() >= 1);
        assert!(info["memory_total_bytes"].is_u64());
    }
}
