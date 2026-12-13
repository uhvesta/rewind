use crate::tools::{call_tool, tool_definitions, ToolDispatchError};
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

pub fn handle_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
        Ok(r) => r,
        Err(e) => {
            return Some(serialize_error(
                Value::Null,
                -32700,
                format!("Parse error: {e}"),
            ));
        }
    };

    if req.jsonrpc.as_deref() != Some("2.0") {
        let id = req.id.unwrap_or(Value::Null);
        return Some(serialize_error(
            id,
            -32600,
            "Invalid Request: jsonrpc must be \"2.0\"".to_string(),
        ));
    }

    let Some(id) = req.id else {
        // Notification (e.g. `notifications/initialized`, `notifications/cancelled`): no response.
        handle_notification(&req.method);
        return None;
    };

    let response = match req.method.as_str() {
        "initialize" => handle_initialize(id, &req.params),
        "ping" => serialize_success(id, json!({})),
        "tools/list" => serialize_success(
            id,
            json!({
                "tools": tool_definitions()
            }),
        ),
        "tools/call" => handle_tools_call(id, req.params),
        other => serialize_error(id, -32601, format!("Method not found: {other}")),
    };

    Some(response)
}

fn handle_notification(method: &str) {
    match method {
        "notifications/initialized" | "notifications/cancelled" => {}
        _ => {}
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

fn handle_tools_call(id: Value, params: Value) -> String {
    let call: ToolCallParams = match serde_json::from_value(params) {
        Ok(p) => p,
        Err(e) => {
            return serialize_error(id, -32602, format!("Invalid params: {e}"));
        }
    };

    match call_tool(&call.name, call.arguments) {
        Ok(val) => {
            let text = serde_json::to_string(&val).unwrap_or_else(|_| val.to_string());
            serialize_success(
                id,
                json!({
                    "content": [
                        {
                            "type": "text",
                            "text": text
                        }
                    ],
                    "isError": false
                }),
            )
        }
        Err(ToolDispatchError::UnknownTool(name)) => {
            serialize_error(id, -32602, format!("Unknown tool: {name}"))
        }
        Err(ToolDispatchError::InvalidParams(msg)) => {
            serialize_error(id, -32602, format!("Invalid params: {msg}"))
        }
        Err(ToolDispatchError::ExecutionError(msg)) => serialize_success(
            id,
            json!({
                "content": [
                    {
                        "type": "text",
                        "text": msg
                    }
                ],
                "isError": true
            }),
        ),
    }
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
