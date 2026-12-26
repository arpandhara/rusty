//! JSON-RPC 2.0 framing, protocol versions, and error codes for `kg mcp`.
//!
//! The transport is newline-delimited JSON over stdio. This module owns the
//! wire types and the small amount of validation shared by both protocol eras;
//! it deliberately does not know about tools or storage.

use serde_json::{Map, Value, json};

/// Current stateless MCP revision.
pub const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";

/// Legacy revisions served through the `initialize` handshake.
pub const LEGACY_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18"];

/// Version echoed when a legacy client requests an unknown revision.
pub const LEGACY_FALLBACK_VERSION: &str = "2025-06-18";

/// Maximum bytes in one request line, excluding the trailing newline.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Read exactly one frame, retaining at most the payload limit and one CR.
/// Oversized frames are drained through LF (or EOF) before returning an error.
pub fn read_frame(
    reader: &mut impl std::io::BufRead,
    buffer: &mut Vec<u8>,
) -> std::io::Result<Option<Result<(), RpcError>>> {
    buffer.clear();
    let mut oversized = false;
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            if buffer.is_empty() && !oversized {
                return Ok(None);
            }
            break;
        }
        let end = bytes.iter().position(|&b| b == b'\n');
        let count = end.unwrap_or(bytes.len());
        if count > MAX_REQUEST_BYTES + 1 - buffer.len() {
            oversized = true;
        } else if !oversized {
            buffer.extend_from_slice(&bytes[..count]);
        }
        reader.consume(count + usize::from(end.is_some()));
        if end.is_some() {
            break;
        }
    }
    if buffer.last() == Some(&b'\r') {
        buffer.pop();
    }
    if oversized || buffer.len() > MAX_REQUEST_BYTES {
        return Ok(Some(Err(RpcError::new(
            INVALID_REQUEST,
            format!("request exceeds the {MAX_REQUEST_BYTES} byte limit"),
        ))));
    }
    Ok(Some(Ok(())))
}

/// Maximum bytes in one serialized JSON-RPC response.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Budget for tool text before the JSON-RPC envelope is measured.
pub const TOOL_TEXT_BYTES: usize = 768 * 1024;

/// Default per-tool token budget (~16 KiB of text/JSON).
pub const DEFAULT_TOKEN_BUDGET: usize = 4096;

/// Default per-tool byte budget derived from [`DEFAULT_TOKEN_BUDGET`].
pub const DEFAULT_TOOL_BUDGET_BYTES: usize = DEFAULT_TOKEN_BUDGET * 4;

/// Default per-response node cap.
pub const DEFAULT_MAX_NODES: usize = 200;

/// Hard per-response node cap.
pub const HARD_MAX_NODES: usize = 1000;

pub const SERVER_NAME: &str = "kg";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const PARSE_ERROR: i32 = -32700;
pub const INVALID_REQUEST: i32 = -32600;
pub const METHOD_NOT_FOUND: i32 = -32601;
pub const INVALID_PARAMS: i32 = -32602;
pub const INTERNAL_ERROR: i32 = -32603;
pub const UNSUPPORTED_PROTOCOL_VERSION: i32 = -32022;

pub const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
pub const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
pub const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

/// A JSON-RPC error object.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            METHOD_NOT_FOUND,
            format!("method '{method}' is not supported in this mode"),
        )
    }

    pub fn unsupported_version(requested: &str) -> Self {
        Self::new(UNSUPPORTED_PROTOCOL_VERSION, "Unsupported protocol version").with_data(json!({
            "supported": [MODERN_PROTOCOL_VERSION],
            "requested": requested,
        }))
    }

    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("code".to_string(), json!(self.code));
        object.insert("message".to_string(), json!(self.message));
        if let Some(data) = &self.data {
            object.insert("data".to_string(), data.clone());
        }
        Value::Object(object)
    }
}

/// A parsed request. `id == None` marks a notification.
#[derive(Debug, Clone)]
pub struct Request {
    pub id: Option<Value>,
    pub method: String,
    pub params: Option<Value>,
}

impl Request {
    pub fn is_notification(&self) -> bool {
        self.id.is_none()
    }

    pub fn params_object(&self) -> Option<&Map<String, Value>> {
        self.params.as_ref().and_then(Value::as_object)
    }
}

/// A failed parse, carrying the id that could be recovered for the error reply.
#[derive(Debug, Clone)]
pub struct ParseFailure {
    pub id: Option<Value>,
    pub error: RpcError,
}

/// Parse one newline-delimited request line.
pub fn parse_request(line: &str) -> Result<Request, ParseFailure> {
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => {
            return Err(ParseFailure {
                id: None,
                error: RpcError::new(PARSE_ERROR, format!("Parse error: {error}")),
            });
        }
    };

    let recovered_id = value.get("id").cloned();
    let Some(object) = value.as_object() else {
        return Err(ParseFailure {
            id: recovered_id,
            error: RpcError::new(INVALID_REQUEST, "Request must be a JSON object"),
        });
    };

    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(ParseFailure {
            id: recovered_id,
            error: RpcError::new(INVALID_REQUEST, "jsonrpc must be \"2.0\""),
        });
    }

    let method = match object.get("method").and_then(Value::as_str) {
        Some(method) => method.to_string(),
        None => {
            return Err(ParseFailure {
                id: recovered_id,
                error: RpcError::new(INVALID_REQUEST, "method must be a string"),
            });
        }
    };

    let id = object.get("id").cloned();
    if let Some(id) = &id
        && !(id.is_string() || id.is_number() || id.is_null())
    {
        return Err(ParseFailure {
            id: recovered_id,
            error: RpcError::new(INVALID_REQUEST, "id must be a string, number, or null"),
        });
    }

    let params = object.get("params").cloned();
    if let Some(params) = &params
        && !params.is_object()
    {
        return Err(ParseFailure {
            id: recovered_id,
            error: RpcError::new(INVALID_REQUEST, "params must be an object"),
        });
    }

    Ok(Request { id, method, params })
}

/// Return the modern `_meta` object when the request carries one.
///
/// A `_meta` object selects modern mode even when it is incomplete; validation
/// then reports the missing required keys as `-32602` instead of silently
/// treating the request as legacy.
pub fn modern_meta(params: Option<&Value>) -> Option<&Map<String, Value>> {
    params?.as_object()?.get("_meta")?.as_object()
}

/// Validate the modern per-request metadata.
pub fn validate_modern_meta(meta: &Map<String, Value>) -> Result<(), RpcError> {
    let version = match meta.get(META_PROTOCOL_VERSION) {
        Some(Value::String(version)) => version.as_str(),
        Some(_) => {
            return Err(RpcError::invalid_params(format!(
                "_meta.{META_PROTOCOL_VERSION} must be a string"
            )));
        }
        None => {
            return Err(RpcError::invalid_params(format!(
                "missing _meta.{META_PROTOCOL_VERSION}"
            )));
        }
    };

    if version != MODERN_PROTOCOL_VERSION {
        return Err(RpcError::unsupported_version(version));
    }

    match meta.get(META_CLIENT_CAPABILITIES) {
        Some(Value::Object(_)) => {}
        Some(_) => {
            return Err(RpcError::invalid_params(format!(
                "_meta.{META_CLIENT_CAPABILITIES} must be an object"
            )));
        }
        None => {
            return Err(RpcError::invalid_params(format!(
                "missing _meta.{META_CLIENT_CAPABILITIES}"
            )));
        }
    }

    if let Some(client_info) = meta.get(META_CLIENT_INFO)
        && !client_info.is_object()
    {
        return Err(RpcError::invalid_params(format!(
            "_meta.{META_CLIENT_INFO} must be an object"
        )));
    }

    Ok(())
}

/// Serialize a successful response.
pub fn success(id: &Option<Value>, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.clone().unwrap_or(Value::Null),
        "result": result,
    })
}

/// Serialize an error response.
pub fn failure(id: &Option<Value>, error: &RpcError) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.clone().unwrap_or(Value::Null),
        "error": error.to_value(),
    })
}

/// Add the modern `resultType` marker to a result object.
pub fn complete(mut result: Value) -> Value {
    if let Some(object) = result.as_object_mut() {
        object.insert("resultType".to_string(), json!("complete"));
    }
    result
}

/// A stable key for a JSON-RPC id, used by the cancellation set.
pub fn id_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_else(|_| "null".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_bounds_fragmented_lines_and_recovers_at_the_next_frame() {
        use std::io::{BufReader, Read};
        let input = std::io::repeat(b'x')
            .take((MAX_REQUEST_BYTES * 12) as u64)
            .chain(&b"\nnext\r\n"[..])
            .chain(std::io::repeat(b'y').take(MAX_REQUEST_BYTES as u64))
            .chain(&b"\r\nlast"[..]);
        let mut reader = BufReader::with_capacity(113, input);
        let mut bytes = Vec::new();
        assert!(
            read_frame(&mut reader, &mut bytes)
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(bytes.capacity() <= 2 * (MAX_REQUEST_BYTES + 1));
        for len in [4, MAX_REQUEST_BYTES, 4] {
            read_frame(&mut reader, &mut bytes)
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(bytes.len(), len);
        }
        assert_eq!(bytes, b"last");
        assert!(read_frame(&mut reader, &mut bytes).unwrap().is_none());
    }

    #[test]
    fn parses_request_and_notification() {
        let request =
            parse_request(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#).unwrap();
        assert_eq!(request.id, Some(json!(1)));
        assert_eq!(request.method, "tools/list");
        assert!(!request.is_notification());

        let notification =
            parse_request(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).unwrap();
        assert!(notification.is_notification());
    }

    #[test]
    fn malformed_json_is_parse_error_with_null_id() {
        let failure = parse_request("{not json").unwrap_err();
        assert_eq!(failure.id, None);
        assert_eq!(failure.error.code, PARSE_ERROR);
    }

    #[test]
    fn wrong_jsonrpc_version_is_invalid_request() {
        let failure = parse_request(r#"{"jsonrpc":"1.0","id":7,"method":"ping"}"#).unwrap_err();
        assert_eq!(failure.id, Some(json!(7)));
        assert_eq!(failure.error.code, INVALID_REQUEST);
    }

    #[test]
    fn non_object_params_are_invalid_request() {
        let failure =
            parse_request(r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":[]}"#).unwrap_err();
        assert_eq!(failure.error.code, INVALID_REQUEST);
    }

    #[test]
    fn modern_meta_detection_and_validation() {
        let params = json!({
            "_meta": {
                META_PROTOCOL_VERSION: MODERN_PROTOCOL_VERSION,
                META_CLIENT_CAPABILITIES: {}
            }
        });
        let meta = modern_meta(Some(&params)).unwrap();
        assert!(validate_modern_meta(meta).is_ok());

        let params = json!({ "_meta": { META_PROTOCOL_VERSION: "1999-01-01", META_CLIENT_CAPABILITIES: {} } });
        let meta = modern_meta(Some(&params)).unwrap();
        let error = validate_modern_meta(meta).unwrap_err();
        assert_eq!(error.code, UNSUPPORTED_PROTOCOL_VERSION);
    }

    #[test]
    fn modern_meta_requires_capabilities() {
        let params = json!({ "_meta": { META_PROTOCOL_VERSION: MODERN_PROTOCOL_VERSION } });
        let meta = modern_meta(Some(&params)).unwrap();
        assert_eq!(validate_modern_meta(meta).unwrap_err().code, INVALID_PARAMS);
    }

    #[test]
    fn incomplete_meta_selects_modern_and_fails_validation() {
        let params = json!({ "_meta": { "something": true } });
        let meta = modern_meta(Some(&params)).unwrap();
        assert_eq!(validate_modern_meta(meta).unwrap_err().code, INVALID_PARAMS);
        assert!(modern_meta(Some(&json!({}))).is_none());
    }

    #[test]
    fn error_and_success_envelopes_are_jsonrpc() {
        let success = success(&Some(json!("a")), json!({ "ok": true }));
        assert_eq!(success["jsonrpc"], "2.0");
        assert_eq!(success["id"], "a");

        let failure = failure(&None, &RpcError::new(METHOD_NOT_FOUND, "nope"));
        assert_eq!(failure["id"], Value::Null);
        assert_eq!(failure["error"]["code"], METHOD_NOT_FOUND);
    }
}
