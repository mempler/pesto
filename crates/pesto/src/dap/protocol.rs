use std::io;
use std::io::BufRead;
use std::io::Write;

use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

const MAX_DAP_CONTENT_LENGTH: usize = 64 * 1024 * 1024;

/// Reads a single DAP JSON message framed with `Content-Length: N\r\n\r\n`.
/// Returns `Ok(None)` on a clean EOF before any header line.
pub(crate) fn read_dap_message(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut saw_any_header = false;
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            if !saw_any_header {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF while reading DAP headers",
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        saw_any_header = true;
        if let Some((name, value)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let len = value.trim().parse::<usize>().map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid Content-Length header: {err}"),
                )
            })?;
            if len > MAX_DAP_CONTENT_LENGTH {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("DAP message too large: {len} bytes"),
                ));
            }
            content_length = Some(len);
        }
    }

    let len = content_length.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Content-Length header in DAP message",
        )
    })?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(Some(value))
}

/// Writes a single DAP JSON message framed with `Content-Length: N\r\n\r\n`.
pub(crate) fn write_dap_message(writer: &mut impl Write, value: &Value) -> io::Result<()> {
    let body =
        serde_json::to_vec(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

pub(crate) fn response_ok(seq: i64, request_seq: i64, command: &str, body: Value) -> Value {
    json!({
        "seq": seq,
        "type": "response",
        "request_seq": request_seq,
        "success": true,
        "command": command,
        "body": body,
    })
}

pub(crate) fn response_err(seq: i64, request_seq: i64, command: &str, message: &str) -> Value {
    json!({
        "seq": seq,
        "type": "response",
        "request_seq": request_seq,
        "success": false,
        "command": command,
        "message": message,
        "body": {
            "error": {
                "id": 1,
                "format": message,
            }
        },
    })
}

pub(crate) fn event(seq: i64, name: &str, body: Value) -> Value {
    json!({
        "seq": seq,
        "type": "event",
        "event": name,
        "body": body,
    })
}

fn default_bazel_command() -> String {
    "build".to_string()
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_attach_port() -> u16 {
    7300
}

fn default_true() -> bool {
    true
}

fn default_launch_timeout_ms() -> u64 {
    60_000
}

fn default_attach_timeout_ms() -> u64 {
    30_000
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LaunchArgs {
    #[serde(default)]
    pub(crate) targets: Vec<String>,
    #[serde(default)]
    pub(crate) target: Option<String>,
    #[serde(default = "default_bazel_command")]
    pub(crate) bazel_command: String,
    #[serde(default)]
    pub(crate) bazel_path: Option<String>,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) bazel_args: Vec<String>,
    #[serde(default)]
    pub(crate) startup_args: Vec<String>,
    #[serde(default = "default_host")]
    pub(crate) host: String,
    #[serde(default)]
    pub(crate) port: Option<u16>,
    #[serde(default = "default_true")]
    pub(crate) reset_analysis: bool,
    #[serde(default)]
    pub(crate) verbose_logging: bool,
    #[serde(default)]
    pub(crate) nobuild: bool,
    #[serde(default = "default_launch_timeout_ms")]
    pub(crate) connect_timeout_ms: u64,
    #[serde(default)]
    pub(crate) path_mappings: Vec<PathMapping>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AttachArgs {
    #[serde(default = "default_host")]
    pub(crate) host: String,
    #[serde(default = "default_attach_port")]
    pub(crate) port: u16,
    #[serde(default = "default_attach_timeout_ms")]
    pub(crate) connect_timeout_ms: u64,
    #[serde(default)]
    pub(crate) path_mappings: Vec<PathMapping>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PathMapping {
    pub(crate) local_root: std::path::PathBuf,
    pub(crate) remote_root: String,
}
