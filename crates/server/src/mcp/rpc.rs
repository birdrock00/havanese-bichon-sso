//
// Copyright (c) 2025-2026 rustmailer.com (https://rustmailer.com)
//
// This file is part of the Bichon Email Archiving Project
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! JSON-RPC 2.0 wire types and method dispatch for the `/mcp` endpoint.
//!
//! Hand-rolled per the protocol research: single messages only (batch
//! requests are rejected by the handler before reaching here), stateless
//! (no session ids), and only the `tools` capability is declared — so
//! `resources/list`, `prompts/list` and anything else honest-returns
//! `-32601` "method not found".

use bichon_core::common::auth::ClientContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::tools;

/// JSON-RPC 2.0 standard error codes.
pub const PARSE_ERROR: i32 = -32700;
pub const INVALID_REQUEST: i32 = -32600;
pub const METHOD_NOT_FOUND: i32 = -32601;
pub const INVALID_PARAMS: i32 = -32602;
pub const INTERNAL_ERROR: i32 = -32603;

/// Protocol versions this server speaks, oldest first.
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];

/// Answered when a client initializes with a version this server does not
/// support (the spec's "another supported version" rule; the latest one).
pub const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";

/// Assumed for post-initialize requests that omit the `MCP-Protocol-Version`
/// header (the spec's backwards-compat rule).
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

pub const JSONRPC_VERSION: &str = "2.0";

pub const SERVER_NAME: &str = "bichon-mcp";

/// Workspace version (the server crate inherits it), same mechanism the
/// dashboard's `system_version` uses via `bichon_version!`.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// A JSON-RPC message id: a number or a string (both legal; `null` is not —
/// an object without `id` is a notification and never parses into this).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum Id {
    Number(serde_json::Number),
    Text(String),
}

/// One incoming JSON-RPC message (single message only — the handler rejects
/// arrays as batches before deserializing).
#[derive(Clone, Debug, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub id: Option<Id>,
    #[serde(default)]
    pub params: Option<Value>,
}

/// The error object of a JSON-RPC error response.
#[derive(Clone, Debug, Serialize)]
pub struct JsonRpcErrorBody {
    pub code: i32,
    pub message: String,
}

/// An outgoing JSON-RPC response envelope. Key order is fixed by the field
/// order: `jsonrpc`, `id`, then exactly one of `result` / `error`.
#[derive(Clone, Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcErrorBody>,
}

impl JsonRpcResponse {
    pub fn success(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION,
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION,
            id,
            result: None,
            error: Some(JsonRpcErrorBody {
                code,
                message: message.into(),
            }),
        }
    }
}

/// A protocol-level failure that aborts a `tools/call` as a JSON-RPC error
/// (unknown tool, invalid arguments, internal fault). Business failures
/// (permission, not found) are *not* these — they become `isError: true`
/// tool results and travel through `Ok`.
#[derive(Clone, Debug)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl RpcError {
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: INVALID_PARAMS,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            code: INTERNAL_ERROR,
            message: message.into(),
        }
    }
}

/// What the handler should send back for a successfully parsed message.
pub enum DispatchOutcome {
    /// A reply for a request (it carried an `id`): HTTP 200 + JSON envelope.
    Respond(JsonRpcResponse),
    /// A notification (no `id`): HTTP 202, empty body, nothing serialized.
    Acknowledge,
}

/// Dispatch one parsed request. The caller has already rejected batches,
/// parse errors, and notifications; this handles the five declared methods
/// and answers everything else with `-32601`.
pub async fn dispatch(request: JsonRpcRequest, context: &ClientContext) -> DispatchOutcome {
    let Some(id) = request.id else {
        // Unreachable from the handler (notifications are answered with 202
        // before dispatch), but kept total: a notification gets no reply.
        return DispatchOutcome::Acknowledge;
    };
    let id = serde_json::to_value(id).unwrap_or(Value::Null);

    if request.jsonrpc != JSONRPC_VERSION {
        return DispatchOutcome::Respond(JsonRpcResponse::error(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request: the jsonrpc field must be \"2.0\"",
        ));
    }

    match request.method.as_str() {
        "initialize" => DispatchOutcome::Respond(JsonRpcResponse::success(
            id,
            initialize_result(request.params.as_ref()),
        )),
        "ping" => DispatchOutcome::Respond(JsonRpcResponse::success(id, json!({}))),
        "tools/list" => DispatchOutcome::Respond(JsonRpcResponse::success(
            id,
            json!({ "tools": tools::tool_definitions() }),
        )),
        "tools/call" => match call_tool_params(request.params.as_ref()) {
            Err(message) => DispatchOutcome::Respond(JsonRpcResponse::error(
                id,
                INVALID_PARAMS,
                message,
            )),
            Ok((name, arguments)) => {
                match tools::call_tool(context, &name, arguments).await {
                    Ok(result) => DispatchOutcome::Respond(JsonRpcResponse::success(id, result)),
                    Err(rpc_error) => {
                        DispatchOutcome::Respond(JsonRpcResponse::error(id, rpc_error.code, rpc_error.message))
                    }
                }
            }
        },
        // `notifications/initialized` arriving *with* an id is not a valid
        // request shape (notifications never carry ids); it is not in the
        // declared method table either, so it answers -32601 like any other
        // undeclared method.
        other => DispatchOutcome::Respond(JsonRpcResponse::error(
            id,
            METHOD_NOT_FOUND,
            format!("Method not found: {other}"),
        )),
    }
}

/// `initialize` result: echo the requested protocol version when supported,
/// else the latest supported one; declare only the `tools` capability.
fn initialize_result(params: Option<&Value>) -> Value {
    let requested = params
        .and_then(|params| params.get("protocolVersion"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
        requested
    } else {
        LATEST_PROTOCOL_VERSION
    };
    json!({
        "protocolVersion": negotiated,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
    })
}

/// Validate `tools/call` params: `{name: string, arguments?: object}`.
/// Unknown extra keys are tolerated (clients may add `_meta`); the arguments
/// object itself is validated per-tool in `tools.rs`.
fn call_tool_params(params: Option<&Value>) -> Result<(String, Value), String> {
    let params =
        params.ok_or_else(|| "Missing params for tools/call".to_string())?;
    let object = params
        .as_object()
        .ok_or_else(|| "tools/call params must be a JSON object".to_string())?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "tools/call params.name must be a string".to_string())?;
    let arguments = match object.get("arguments") {
        None => json!({}),
        Some(Value::Object(_)) => object["arguments"].clone(),
        Some(_) => {
            return Err(
                "tools/call params.arguments must be a JSON object".to_string()
            )
        }
    };
    Ok((name.to_string(), arguments))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_id_as_number_and_string() {
        let numeric: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#).unwrap();
        assert_eq!(numeric.id, Some(Id::Number(serde_json::Number::from(7))));

        let textual: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":"abc","method":"ping"}"#).unwrap();
        assert_eq!(textual.id, Some(Id::Text("abc".to_string())));

        let notification: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .unwrap();
        assert_eq!(notification.id, None);
    }

    #[test]
    fn response_envelope_key_order_and_shape() {
        let ok = JsonRpcResponse::success(json!(1), json!({"ok": true}));
        assert_eq!(
            serde_json::to_string(&ok).unwrap(),
            r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#
        );

        let err = JsonRpcResponse::error(Value::Null, METHOD_NOT_FOUND, "Method not found: x");
        assert_eq!(
            serde_json::to_string(&err).unwrap(),
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32601,"message":"Method not found: x"}}"#
        );
    }

    #[test]
    fn version_negotiation_echoes_supported_and_falls_back() {
        for supported in SUPPORTED_PROTOCOL_VERSIONS {
            let params = json!({ "protocolVersion": supported });
            let result = initialize_result(Some(&params));
            assert_eq!(result["protocolVersion"], json!(supported));
        }
        let result = initialize_result(Some(&json!({ "protocolVersion": "2026-07-28" })));
        assert_eq!(result["protocolVersion"], json!(LATEST_PROTOCOL_VERSION));

        // Missing params / missing protocolVersion fall back too.
        assert_eq!(
            initialize_result(None)["protocolVersion"],
            json!(LATEST_PROTOCOL_VERSION)
        );
        assert_eq!(
            initialize_result(Some(&json!({})))["protocolVersion"],
            json!(LATEST_PROTOCOL_VERSION)
        );
    }

    #[test]
    fn initialize_declares_only_tools_capability() {
        let result = initialize_result(Some(&json!({ "protocolVersion": "2025-06-18" })));
        assert_eq!(result["capabilities"], json!({ "tools": { "listChanged": false } }));
        assert_eq!(result["serverInfo"]["name"], json!(SERVER_NAME));
        assert!(!result["serverInfo"]["version"]
            .as_str()
            .unwrap_or("")
            .is_empty());
    }
}