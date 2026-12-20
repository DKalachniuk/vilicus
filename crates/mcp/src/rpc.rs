//! The JSON-RPC 2.0 subset MCP uses over stdio: one JSON object per line each way. Requests
//! are answered, notifications and responses are not, and a line that isn't a request gets an
//! error with id null; the server goes on either way.

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
};

/// The line isn't JSON.
pub(crate) const PARSE_ERROR: i64 = -32700;
/// JSON, but not a request, notification or response.
pub(crate) const INVALID_REQUEST: i64 = -32600;
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const INVALID_PARAMS: i64 = -32602;
pub(crate) const INTERNAL_ERROR: i64 = -32603;

/// The MCP version answered when the client names none.
const DEFAULT_PROTOCOL: &str = "2025-06-18";

/// What one line from the client is.
#[derive(Debug, PartialEq)]
pub(crate) enum Incoming {
    /// A request, to be answered with its `id`.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// A notification, or a response to a request this server never sends: no answer.
    Ignored,
    /// Not a message: the error line to answer with.
    Invalid(String),
}

/// Reads one line (without its line break).
pub(crate) fn parse(line: &str) -> Incoming {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Incoming::Invalid(error(&Value::Null, PARSE_ERROR, "Parse error"));
    };
    let Value::Object(mut msg) = value else {
        return Incoming::Invalid(error(&Value::Null, INVALID_REQUEST, "Invalid request"));
    };
    let id = msg.remove("id");
    match msg.remove("method") {
        Some(Value::String(method)) => match id {
            Some(id) => Incoming::Request {
                id,
                method,
                params: msg.remove("params").unwrap_or_else(|| json!({})),
            },
            None => Incoming::Ignored,
        },
        None if id.is_some() && (msg.contains_key("result") || msg.contains_key("error")) => {
            Incoming::Ignored
        }
        _ => {
            let id = id.unwrap_or(Value::Null);
            Incoming::Invalid(error(&id, INVALID_REQUEST, "Invalid request"))
        }
    }
}

/// The answer line to request `id`.
pub(crate) fn answer(id: &Value, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

/// The error line for request `id` (null when it couldn't be read).
pub(crate) fn error(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

/// The answer to `initialize`: the client's own protocol version, tools, and who this is.
pub(crate) fn initialized(params: &Value) -> Value {
    let version = (params["protocolVersion"].as_str()).unwrap_or(DEFAULT_PROTOCOL);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "vilicus", "version": env!("CARGO_PKG_VERSION")},
    })
}

/// Stop the connection on an oversized request, even if its delimiter never arrives.
// Leave room for the tool-specific size errors existing clients receive on large pastes.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) async fn read_line(input: &mut (impl AsyncBufRead + Unpin), line: &mut Vec<u8>) -> bool {
    line.clear();
    matches!(input.take(MAX_LINE_BYTES as u64 + 1).read_until(b'\n', line).await,
        Ok(n) if n > 0 && n <= MAX_LINE_BYTES)
}

/// Writes each line of `queue` to `output`, flushed, until the queue closes or the output fails:
/// the only writer, so lines never mix.
pub(crate) async fn write_lines<W: AsyncWrite + Unpin>(
    mut output: W,
    mut queue: mpsc::Receiver<String>,
) {
    while let Some(mut line) = queue.recv().await {
        line.push('\n');
        if output.write_all(line.as_bytes()).await.is_err() || output.flush().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn input_stops_at_the_frame_limit_with_or_without_a_newline() {
        let mut line = Vec::new();
        let full = vec![b' '; MAX_LINE_BYTES];
        assert!(read_line(&mut full.as_slice(), &mut line).await);
        for last in *b"\n " {
            let mut over = full.clone();
            over.extend([last, b'x']);
            let mut input = over.as_slice();
            assert!(!read_line(&mut input, &mut line).await);
            assert_eq!(input, b"x");
        }
    }

    fn code(line: &str) -> (Value, i64) {
        let v: Value = serde_json::from_str(line).unwrap();
        (v["id"].clone(), v["error"]["code"].as_i64().unwrap())
    }

    #[test]
    fn lines_are_requests_notifications_or_errors() {
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#),
            Incoming::Request {
                id: json!(1),
                method: "ping".into(),
                params: json!({}),
            }
        );
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":"a","method":"tools/call","params":{"name":"x"}}"#),
            Incoming::Request {
                id: json!("a"),
                method: "tools/call".into(),
                params: json!({"name": "x"}),
            }
        );
        for ignored in [
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":4,"result":{}}"#,
            r#"{"jsonrpc":"2.0","id":4,"error":{"code":1,"message":"no"}}"#,
        ] {
            assert_eq!(parse(ignored), Incoming::Ignored, "{ignored}");
        }
        let Incoming::Invalid(line) = parse("not json") else {
            panic!("not an error")
        };
        assert_eq!(code(&line), (Value::Null, PARSE_ERROR));
        for invalid in ["[1]", "3", r#"{"jsonrpc":"2.0","method":5}"#] {
            let Incoming::Invalid(line) = parse(invalid) else {
                panic!("{invalid} is no error")
            };
            assert_eq!(code(&line), (Value::Null, INVALID_REQUEST), "{invalid}");
        }
        let Incoming::Invalid(line) = parse(r#"{"jsonrpc":"2.0","id":9}"#) else {
            panic!("not an error")
        };
        assert_eq!(code(&line), (json!(9), INVALID_REQUEST));
    }

    #[test]
    fn initialize_echoes_the_clients_version() {
        let result = initialized(&json!({"protocolVersion": "2024-11-05"}));
        assert_eq!(result["protocolVersion"], "2024-11-05");
        assert_eq!(result["capabilities"], json!({"tools": {}}));
        assert_eq!(result["serverInfo"]["name"], "vilicus");
        let result = initialized(&json!({}));
        assert_eq!(result["protocolVersion"], DEFAULT_PROTOCOL);
    }
}
