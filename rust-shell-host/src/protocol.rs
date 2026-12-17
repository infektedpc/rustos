//! Wire protocols.
//!
//! Seat input (into the host): NDJSON, one event per line:
//! `{"type":"pointer","kind":"down|move|up|dblclick","x":N,"y":N}`,
//! `{"type":"click","component":"taskbar","id":"app-files"}`,
//! `{"type":"type","component":"launcher","text":"term"}`,
//! `{"type":"key","component":"terminal","key":"Enter"}`.
//! `component` is optional for type/key/click: the host routes
//! to the focused component from the last frame header.
//!
//! Live runtime protocol (host <-> future runtime): framed
//! messages, 4-byte big-endian header length + JSON header +
//! `payload_len` raw bytes. Runtime -> host: `hello`
//! {version,width,height,focused?}, `frame`
//! {seq,width,height,cursor_name,cursor_x,cursor_y,focused?,
//! format:"rgba8"} + RGBA payload. Host -> runtime: `input`
//! messages in `rt_pointer` / `__rtDispatch` shape and `tick`
//! {advance_ms}. Today's runtime has no such socket (scripted
//! `--event` + PPM frame files); the legacy adapter in host.rs
//! speaks that seam, and this protocol is the documented
//! runtime-side addition (README note for the tok-ui chat).

use std::io::{self, Read, Write};

use serde::Deserialize;
use serde_json::{json, Value};

pub const PROTOCOL_VERSION: u64 = 1;
pub const MAX_HEADER_BYTES: usize = 64 * 1024;
pub const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_INPUT_LINE_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SeatEvent {
    Pointer {
        kind: String,
        x: i32,
        y: i32,
    },
    Click {
        component: Option<String>,
        id: String,
    },
    Type {
        component: Option<String>,
        text: String,
    },
    Key {
        component: Option<String>,
        key: String,
    },
    Tick {
        advance_ms: u64,
    },
}

impl SeatEvent {
    pub fn validate(&self) -> Result<(), String> {
        if let SeatEvent::Pointer { kind, .. } = self {
            if !matches!(kind.as_str(), "down" | "move" | "up" | "dblclick") {
                return Err(format!("unknown pointer kind {kind:?}"));
            }
        }
        Ok(())
    }

    /// Host -> runtime message, in the runtime's own shapes:
    /// pointer is `rt_pointer(kind,x,y)`; click/type/key are
    /// `__rtDispatch(component,id,event,payload)` fields.
    pub fn runtime_message(&self, focused: Option<&str>) -> Value {
        match self {
            SeatEvent::Pointer { kind, x, y } => json!({
                "v": PROTOCOL_VERSION,
                "type": "input",
                "event": "pointer",
                "kind": kind,
                "x": x,
                "y": y,
            }),
            SeatEvent::Click { component, id } => json!({
                "v": PROTOCOL_VERSION,
                "type": "input",
                "event": "dispatch",
                "component": component.as_deref().or(focused),
                "id": id,
                "dispatch_event": "click",
                "payload": {},
            }),
            SeatEvent::Type { component, text } => json!({
                "v": PROTOCOL_VERSION,
                "type": "input",
                "event": "dispatch",
                "component": component.as_deref().or(focused),
                "id": "",
                "dispatch_event": "input",
                "payload": {"text": text},
            }),
            SeatEvent::Key { component, key } => json!({
                "v": PROTOCOL_VERSION,
                "type": "input",
                "event": "dispatch",
                "component": component.as_deref().or(focused),
                "id": "",
                "dispatch_event": "key",
                "payload": {"key": key},
            }),
            SeatEvent::Tick { advance_ms } => json!({
                "v": PROTOCOL_VERSION,
                "type": "tick",
                "advance_ms": advance_ms,
            }),
        }
    }

    /// Today's runtime seam: a scripted `--event` spec string.
    /// Pointer/tick need no component; click can use the legacy
    /// focused form; type/key need a component (explicit or the
    /// host's focused tracking) or this is a clean error.
    pub fn legacy_event_spec(&self, focused: Option<&str>) -> Result<String, String> {
        match self {
            SeatEvent::Pointer { kind, x, y } => Ok(format!("pointer:{kind}:{x},{y}")),
            SeatEvent::Click { component, id } => match component.as_deref().or(focused) {
                Some(component) => Ok(format!("click:{component}:{id}")),
                None => Ok(format!("click::{id}")),
            },
            SeatEvent::Type { component, text } => {
                let component = component
                    .as_deref()
                    .or(focused)
                    .ok_or("type event needs a component (none focused)")?;
                Ok(format!("type:{component}:{text}"))
            }
            SeatEvent::Key { component, key } => {
                let component = component
                    .as_deref()
                    .or(focused)
                    .ok_or("key event needs a component (none focused)")?;
                Ok(format!("key:{component}:{key}"))
            }
            SeatEvent::Tick { advance_ms } => Ok(format!("advance:{advance_ms}")),
        }
    }
}

/// Write one framed message: BE u32 header length, JSON header
/// (with `payload_len` inserted), then the raw payload.
pub fn write_message(writer: &mut impl Write, header: &Value, payload: &[u8]) -> io::Result<()> {
    let mut header = header.clone();
    header["payload_len"] = json!(payload.len());
    let header_bytes = serde_json::to_vec(&header).expect("header is JSON");
    writer.write_all(&(header_bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&header_bytes)?;
    writer.write_all(payload)?;
    writer.flush()
}

/// Read one framed message. `Ok(None)` is a clean EOF before a
/// new header. Oversize header/payload is an error, never an
/// unbounded allocation.
pub fn read_message(reader: &mut impl Read) -> io::Result<Option<(Value, Vec<u8>)>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let header_len = u32::from_be_bytes(len_buf) as usize;
    if header_len > MAX_HEADER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("header {header_len} bytes exceeds {MAX_HEADER_BYTES} cap"),
        ));
    }
    let mut header_bytes = vec![0u8; header_len];
    reader.read_exact(&mut header_bytes)?;
    let header: Value = serde_json::from_slice(&header_bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad header JSON: {e}")))?;
    let payload_len = header
        .get("payload_len")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    if payload_len > MAX_PAYLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("payload {payload_len} bytes exceeds {MAX_PAYLOAD_BYTES} cap"),
        ));
    }
    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload)?;
    Ok(Some((header, payload)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn seat_event_translation_exact() {
        let pointer: SeatEvent =
            serde_json::from_str(r#"{"type":"pointer","kind":"down","x":10,"y":20}"#).unwrap();
        pointer.validate().unwrap();
        assert_eq!(
            pointer.runtime_message(None),
            json!({"v":1,"type":"input","event":"pointer","kind":"down","x":10,"y":20})
        );
        assert_eq!(
            pointer.legacy_event_spec(None).unwrap(),
            "pointer:down:10,20"
        );

        let key: SeatEvent = serde_json::from_str(r#"{"type":"key","key":"Enter"}"#).unwrap();
        assert_eq!(
            key.runtime_message(Some("terminal"))["component"],
            "terminal"
        );
        assert_eq!(
            key.legacy_event_spec(Some("terminal")).unwrap(),
            "key:terminal:Enter"
        );
        assert!(key.legacy_event_spec(None).is_err());

        let bad: SeatEvent =
            serde_json::from_str(r#"{"type":"pointer","kind":"hover","x":0,"y":0}"#).unwrap();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn framing_round_trip_and_caps() {
        let mut buf = Vec::new();
        write_message(&mut buf, &json!({"type":"frame","seq":3}), b"pixels").unwrap();
        let mut cursor = Cursor::new(buf);
        let (header, payload) = read_message(&mut cursor).unwrap().unwrap();
        assert_eq!(header["seq"], 3);
        assert_eq!(payload, b"pixels");
        assert!(read_message(&mut cursor).unwrap().is_none());

        let mut huge = Vec::new();
        huge.extend_from_slice(&((MAX_HEADER_BYTES + 1) as u32).to_be_bytes());
        assert!(read_message(&mut Cursor::new(huge)).is_err());
    }
}
