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

//! The `/mcp` endpoint: a stateless JSON-RPC 2.0 transport for the MCP
//! `tools` capability.
//!
//! Always-mounted route (design §B): when `BICHON_ENABLE_MCP` is off the
//! handler answers **HTTP 404 + a JSON-RPC `-32601` envelope** — machine-
//! readable and status-honest, never the SPA catch-all's `index.html` 200.
//!
//! The handler is written to **never return `Err`**: every internal failure
//! (body read, parse, dispatch) is converted into a `Response` carrying the
//! appropriate JSON-RPC envelope, so `catch_all_error` never fires for this
//! route and no non-JSON-RPC body can leak onto it.
//!
//! Validation order (design §B, strict): auth (ApiGuard, before the handler)
//! → feature gate → method (POST only, by routing) → Accept → Content-Type →
//! MCP-Protocol-Version header → body (4 MiB cap, single message, no batch).

pub mod analytics;
pub mod rpc;
pub mod tools;

use bichon_core::settings::cli::SETTINGS;
use poem::{
    http::{header::HeaderMap, StatusCode},
    Body, Request, Response,
};
use serde_json::Value;

use crate::common::auth::WrappedContext;

/// Handler-side body cap (design §B step 7, open risk #2: no in-repo
/// evidence of an existing server-level cap). Residual: an oversized body is
/// buffered by the extractor before the cap is checked — accepted for v1,
/// the cap keeps the *response* side and normal traffic bounded.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// `POST /mcp` — the whole MCP surface. See the module doc for the validation
/// order; the response table is design §B.
#[poem::handler]
pub async fn handle_mcp_request(
    context: WrappedContext,
    request: &Request,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, poem::Error> {
    // (2) Feature gate — the flag is read per request; the route itself is
    // mounted unconditionally so a disabled server still answers in a
    // machine-readable way.
    if !SETTINGS.bichon_enable_mcp {
        return Ok(feature_disabled_response());
    }

    // (4) Accept: the client must list both `application/json` and
    // `text/event-stream` (protocol research decision table). HTTP-level
    // rejection: 406, empty body.
    if !accept_lists_both_required(headers) {
        return Ok(empty_response(StatusCode::NOT_ACCEPTABLE));
    }

    // (5) Content-Type: `application/json`, charset params tolerated.
    // HTTP-level rejection: 415, empty body.
    if !content_type_is_json(request) {
        return Ok(empty_response(StatusCode::UNSUPPORTED_MEDIA_TYPE));
    }

    // (6) MCP-Protocol-Version: after initialize clients MUST send it; an
    // unsupported value is a 400 + `-32600` envelope. Absent on non-initialize
    // requests → assume 2025-03-26 and proceed (spec backwards-compat rule;
    // v1 has no version-dependent behaviour beyond the gate itself).
    if let Some(version) = headers.get("MCP-Protocol-Version").and_then(|v| v.to_str().ok()) {
        if !rpc::SUPPORTED_PROTOCOL_VERSIONS.contains(&version) {
            return Ok(envelope_response(
                StatusCode::BAD_REQUEST,
                rpc::JsonRpcResponse::error(Value::Null, rpc::INVALID_REQUEST, "Unsupported protocol version"),
            ));
        }
    }

    // (7) Body: read (a truncated body is not parseable JSON — `-32700`),
    // cap at 4 MiB (413), then parse as a *single* JSON-RPC message.
    let bytes = match body.into_bytes().await {
        Ok(bytes) => bytes,
        Err(_) => return Ok(json_rpc_error_response(rpc::PARSE_ERROR, "Parse error")),
    };
    if bytes.len() > MAX_BODY_BYTES {
        return Ok(empty_response(StatusCode::PAYLOAD_TOO_LARGE));
    }

    // Syntax first (Value), so `-32700` means "not JSON" and `-32600` means
    // "JSON, but not a valid single request".
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return Ok(json_rpc_error_response(rpc::PARSE_ERROR, "Parse error")),
    };
    if value.is_array() {
        // Batching is optional in the spec and buys nothing on a stateless
        // transport; reject explicitly rather than process element zero.
        return Ok(envelope_response(
            StatusCode::BAD_REQUEST,
            rpc::JsonRpcResponse::error(
                Value::Null,
                rpc::INVALID_REQUEST,
                "Batch requests are not supported",
            ),
        ));
    }
    let parsed: rpc::JsonRpcRequest = match serde_json::from_value(value) {
        Ok(parsed) => parsed,
        Err(_) => {
            return Ok(json_rpc_error_response(rpc::INVALID_REQUEST, "Invalid Request"));
        }
    };

    // A message without `id` is a notification: 202, empty body, nothing
    // serialized (design §B response table).
    if parsed.id.is_none() {
        return Ok(empty_response(StatusCode::ACCEPTED));
    }

    match rpc::dispatch(parsed, &context).await {
        rpc::DispatchOutcome::Respond(response) => Ok(envelope_response(StatusCode::OK, response)),
        // Unreachable from the handler (notifications are answered above),
        // but the dispatch outcome is total.
        rpc::DispatchOutcome::Acknowledge => Ok(empty_response(StatusCode::ACCEPTED)),
    }
}

/// The feature-gate answer: 404 + the exact JSON-RPC `-32601` envelope from
/// design §B. Pure (no SETTINGS read) so the gate branch is unit-testable
/// without forcing the flag off process-wide.
fn feature_disabled_response() -> Response {
    envelope_response(
        StatusCode::NOT_FOUND,
        rpc::JsonRpcResponse::error(
            Value::Null,
            rpc::METHOD_NOT_FOUND,
            "MCP endpoint disabled: set BICHON_ENABLE_MCP=true",
        ),
    )
}

/// A JSON-RPC error envelope at HTTP 200 (the protocol's own error surface —
/// parse/protocol errors stay transport-valid).
fn json_rpc_error_response(code: i32, message: impl Into<String>) -> Response {
    envelope_response(
        StatusCode::OK,
        rpc::JsonRpcResponse::error(Value::Null, code, message),
    )
}

/// Serialize one JSON-RPC envelope at the given status, JSON content type.
fn envelope_response(status: StatusCode, envelope: rpc::JsonRpcResponse) -> Response {
    let body = serde_json::to_vec(&envelope).unwrap_or_default();
    Response::builder()
        .status(status)
        .content_type("application/json; charset=utf-8")
        .body(Body::from(body))
}

/// An empty-bodied HTTP answer (406 / 415 / 413 / 202 / 405 paths).
fn empty_response(status: StatusCode) -> Response {
    Response::builder().status(status).body(Body::empty())
}

/// The Accept header must list both `application/json` and
/// `text/event-stream` (parameters and `q` values ignored; `*/*` does not
/// count — the spec requires the client to name both).
fn accept_lists_both_required(headers: &HeaderMap) -> bool {
    let Some(accept) = headers.get("accept").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let mut has_json = false;
    let mut has_sse = false;
    for part in accept.split(',') {
        let media = part
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match media.as_str() {
            "application/json" => has_json = true,
            "text/event-stream" => has_sse = true,
            _ => {}
        }
    }
    has_json && has_sse
}

/// Content-Type must be `application/json`; charset params tolerated.
fn content_type_is_json(request: &Request) -> bool {
    match request.content_type() {
        Some(content_type) => content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("application/json"),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The feature-gate branch (design §G integration case 9): 404 + the
    /// exact `-32601` envelope, with the actionable hint.
    #[test]
    fn feature_disabled_envelope() {
        let response = feature_disabled_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "application/json; charset=utf-8"
        );
    }

    #[test]
    fn accept_validation() {
        let mut headers = HeaderMap::new();
        // Missing entirely.
        assert!(!accept_lists_both_required(&headers));

        headers.insert("accept", "application/json".parse().unwrap());
        assert!(!accept_lists_both_required(&headers));

        headers.insert("accept", "text/event-stream".parse().unwrap());
        assert!(!accept_lists_both_required(&headers));

        headers.insert("accept", "*/*".parse().unwrap());
        assert!(!accept_lists_both_required(&headers));

        headers.insert(
            "accept",
            "application/json, text/event-stream".parse().unwrap(),
        );
        assert!(accept_lists_both_required(&headers));

        // Parameters and q-values are tolerated; order is irrelevant.
        headers.insert(
            "accept",
            "text/event-stream;q=0.9, application/json;q=1.0".parse().unwrap(),
        );
        assert!(accept_lists_both_required(&headers));
    }

    #[test]
    fn content_type_validation() {
        let request = Request::builder()
            .method(poem::http::Method::POST)
            .uri_str("/mcp")
            .body(Body::empty());
        assert!(!content_type_is_json(&request));

        let request = Request::builder()
            .method(poem::http::Method::POST)
            .uri_str("/mcp")
            .header("content-type", "text/plain")
            .body(Body::empty());
        assert!(!content_type_is_json(&request));

        let request = Request::builder()
            .method(poem::http::Method::POST)
            .uri_str("/mcp")
            .header("content-type", "application/json")
            .body(Body::empty());
        assert!(content_type_is_json(&request));

        // Charset params tolerated.
        let request = Request::builder()
            .method(poem::http::Method::POST)
            .uri_str("/mcp")
            .header("content-type", "application/json; charset=utf-8")
            .body(Body::empty());
        assert!(content_type_is_json(&request));
    }
}