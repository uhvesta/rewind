use crate::tools::{execute_tool, prepare_call, tool_definitions, ToolDispatchError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const SUPPORTED_VERSIONS: [&str; 2] = ["2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

#[derive(Deserialize)]
struct JsonRpcRequest {
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Serialize)]
struct JsonRpcSuccess {
    jsonrpc: &'static str,
    id: Value,
    result: Value,
}

#[derive(Serialize)]
struct JsonRpcErrorBody {
    code: i64,
    message: String,
}

#[derive(Serialize)]
struct JsonRpcErrorResponse {
    jsonrpc: &'static str,
    id: Value,
    error: JsonRpcErrorBody,
}

/// What the server loop must do with one input line.
pub enum Incoming {
    /// Answer immediately with this line.
    Respond(String),
    /// Nothing to answer (blank line or an ignored notification).
    Nothing,
    /// `notifications/cancelled` for this request id.
    Cancel(Value),
    /// A validated `tools/call`, to be executed under a deadline.
    Call {
        id: Value,
        name: String,
        args: Value,
        timeout_s: u64,
    },
}

pub fn classify(line: &str) -> Incoming {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Incoming::Nothing;
    }

    let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
        Ok(r) => r,
        Err(e) => {
            return Incoming::Respond(serialize_error(
                Value::Null,
                -32700,
                format!("Parse error: {e}"),
            ));
        }
    };

    if req.jsonrpc.as_deref() != Some("2.0") {
        let id = req.id.unwrap_or(Value::Null);
        return Incoming::Respond(serialize_error(
            id,
            -32600,
            "Invalid Request: jsonrpc must be \"2.0\"".to_string(),
        ));
    }

    let Some(id) = req.id else {
        // Notifications get no response; a cancellation stops its in-flight call.
        return match (req.method.as_str(), req.params.get("requestId")) {
            ("notifications/cancelled", Some(rid)) => Incoming::Cancel(rid.clone()),
            _ => Incoming::Nothing,
        };
    };

    Incoming::Respond(match req.method.as_str() {
        "initialize" => handle_initialize(id, &req.params),
        "ping" => serialize_success(id, json!({})),
        "tools/list" => serialize_success(
            id,
            json!({
                "tools": tool_definitions()
            }),
        ),
        "tools/call" => {
            let call: ToolCallParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => {
                    return Incoming::Respond(serialize_error(
                        id,
                        -32602,
                        format!("Invalid params: {e}"),
                    ))
                }
            };
            match prepare_call(&call.name, call.arguments) {
                Ok((args, timeout_s)) => {
                    return Incoming::Call {
                        id,
                        name: call.name,
                        args,
                        timeout_s,
                    }
                }
                Err(e) => dispatch_error(id, e),
            }
        }
        other => serialize_error(id, -32601, format!("Method not found: {other}")),
    })
}

/// Handle one line synchronously (tool calls run inline, without a deadline).
#[cfg_attr(not(test), allow(dead_code))]
pub fn handle_line(line: &str) -> Option<String> {
    match classify(line) {
        Incoming::Respond(s) => Some(s),
        Incoming::Nothing | Incoming::Cancel(_) => None,
        Incoming::Call { id, name, args, .. } => Some(execute_call(id, &name, args)),
    }
}

/// Run a prepared call and render its JSON-RPC response.
pub fn execute_call(id: Value, name: &str, args: Value) -> String {
    match execute_tool(name, args) {
        Ok(val) => {
            let text = serde_json::to_string(&val).unwrap_or_else(|_| val.to_string());
            serialize_success(
                id,
                json!({
                    "content": [{"type": "text", "text": text}],
                    "isError": false
                }),
            )
        }
        Err(e) => dispatch_error(id, e),
    }
}

/// `isError` result whose text is a JSON object `{"error": {...}, "next": [...]}`.
fn tool_error_result(id: Value, body: Value) -> String {
    let text = serde_json::to_string(&body).unwrap_or_else(|_| body.to_string());
    serialize_success(
        id,
        json!({
            "content": [{"type": "text", "text": text}],
            "isError": true
        }),
    )
}

/// Reply for a call the server stopped itself (deadline or cancellation)
/// because its in-process work could not be interrupted in time.
pub fn stopped_response(id: Value, kind: &str, timeout_s: u64) -> String {
    let message = if kind == "timeout" {
        format!("tool call exceeded its {timeout_s}s deadline; it could not be interrupted and was abandoned")
    } else {
        "tool call was cancelled; it could not be interrupted and was abandoned".to_string()
    };
    let next: Vec<&str> = if kind == "timeout" {
        vec!["Raise `timeout_s` (or REWIND_MCP_TOOL_TIMEOUT_S), or narrow the call."]
    } else {
        vec![]
    };
    tool_error_result(
        id,
        json!({"error": {"kind": kind, "message": message}, "next": next}),
    )
}

/// JSON-RPC error for an input line longer than the request cap.
pub fn too_large_response(len: usize, cap: usize) -> String {
    serialize_error(
        Value::Null,
        -32600,
        format!(
            "Invalid Request: request line of {len} bytes exceeds the {cap}-byte limit (REWIND_MCP_MAX_REQUEST_BYTES)"
        ),
    )
}

fn dispatch_error(id: Value, e: ToolDispatchError) -> String {
    match e {
        ToolDispatchError::UnknownTool(name) => {
            serialize_error(id, -32602, format!("Unknown tool: {name}"))
        }
        ToolDispatchError::InvalidParams(msg) => {
            serialize_error(id, -32602, format!("Invalid params: {msg}"))
        }
        ToolDispatchError::ExecutionError(msg) => {
            // CLI failures already carry the structured body; anything else
            // (an in-process failure) is wrapped as kind `tool_error`.
            let body = match serde_json::from_str::<Value>(&msg) {
                Ok(v) if v.get("error").map_or(false, Value::is_object) => v,
                _ => json!({"error": {"kind": "tool_error", "message": msg}, "next": []}),
            };
            tool_error_result(id, body)
        }
    }
}

fn handle_initialize(id: Value, params: &Value) -> String {
    let requested = params
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);

    let negotiated = if SUPPORTED_VERSIONS.contains(&requested) {
        requested
    } else {
        DEFAULT_PROTOCOL_VERSION
    };

    serialize_success(
        id,
        json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {
                    "listChanged": false
                }
            },
            "serverInfo": {
                "name": "rewind-mcp",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
    )
}

#[derive(Deserialize)]
struct ToolCallParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

fn serialize_success(id: Value, result: Value) -> String {
    serde_json::to_string(&JsonRpcSuccess {
        jsonrpc: "2.0",
        id,
        result,
    })
    .expect("JSON serialization of JsonRpcSuccess cannot fail")
}

fn serialize_error(id: Value, code: i64, message: String) -> String {
    serde_json::to_string(&JsonRpcErrorResponse {
        jsonrpc: "2.0",
        id,
        error: JsonRpcErrorBody { code, message },
    })
    .expect("JSON serialization of JsonRpcErrorResponse cannot fail")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_supported_protocol_versions_and_ignores_notifications() {
        for version in ["2024-11-05", "2025-03-26"] {
            let req = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": version,
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "1.0" }
                }
            })
            .to_string();
            let resp: Value = serde_json::from_str(&handle_line(&req).unwrap()).unwrap();
            assert_eq!(resp["result"]["protocolVersion"], version);
            assert_eq!(resp["result"]["serverInfo"]["name"], "rewind-mcp");
        }

        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        })
        .to_string();
        assert!(handle_line(&notif).is_none());

        let ping = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "ping"
        })
        .to_string();
        let ping_resp: Value = serde_json::from_str(&handle_line(&ping).unwrap()).unwrap();
        assert_eq!(ping_resp["id"], 2);
        assert_eq!(ping_resp["result"], json!({}));
    }

    #[test]
    fn lists_all_eleven_tools_with_valid_schemas() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list"
        })
        .to_string();
        let resp: Value = serde_json::from_str(&handle_line(&req).unwrap()).unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec![
                "rewind_check",
                "rewind_replay",
                "rewind_fork",
                "rewind_events",
                "rewind_where",
                "rewind_ls",
                "rewind_gradle_check_build",
                "rewind_gradle_diagnose",
                "rewind_prove",
                "rewind_why_no_repro",
                "rewind_repro",
                "rewind_why_failed",
                "rewind_audit_classpath",
                "rewind_verify_cache",
                "rewind_verify_inputs",
                "rewind_triage",
                "rewind_bisect_order",
                "rewind_unleash",
                "rewind_audit_bytecode",
                "rewind_slice_crash",
                "rewind_verify_config_cache",
                "rewind_verify_ic",
                "rewind_import_failure",
                "rewind_classify_diff",
            ]
        );
        for t in tools {
            assert_eq!(t["inputSchema"]["type"], "object");
        }
    }
}
