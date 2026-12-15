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

//! MCP endpoint tests (design §G).
//!
//! The pure test (tool definitions) needs no environment. The integration
//! tests boot the `/mcp` route with the real middleware chain (ApiGuard +
//! ErrorCapture + Timeout, §G's first option) against the `setup()`-initialized
//! environment; `setup()` sets `BICHON_ENABLE_MCP=true` before the first
//! SETTINGS use so the feature gate is open for the whole binary.
//!
//! The feature-off gate branch (design §G integration case 9) cannot be
//! reached over HTTP here — settings are a process-wide LazyLock — so it is
//! unit-tested directly in `mcp/mod.rs` (`feature_disabled_envelope`).
//!
//! All fixtures are synthetic (`example.test` addresses, fabricated names);
//! nothing here touches the network or a real IMAP server.

use std::collections::BTreeMap;

use bichon_core::users::role::{DEFAULT_ACCOUNT_VIEWER_ROLE_ID, DEFAULT_MEMBER_ROLE_ID};
use poem::test::TestClient;
use poem::{post, Endpoint, EndpointExt, Route};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{admin_token, build_api_route, setup};
use crate::{
    common::{auth::ApiGuard, error::ErrorCapture, timeout::Timeout},
    mcp::{handle_mcp_request, tools::tool_definitions},
};

/// The Accept header every spec-compliant MCP client sends (protocol
/// research: both media types are mandatory).
const JSON_AND_SSE: &str = "application/json, text/event-stream";

/// The 12 tool names, sorted — the exact set §F step 2 asserts over the wire
/// and the Pro-docs contract (docs-pro-mcp.md).
const TWELVE_TOOL_NAMES: [&str; 12] = [
    "get_account_stats",
    "get_attachment",
    "get_email_content",
    "get_envelope",
    "get_thread",
    "list_accounts",
    "list_contacts",
    "list_mailboxes",
    "run_analytics_query",
    "search_attachments",
    "search_emails",
    "list_tags",
];

fn mcp_client() -> TestClient<impl Endpoint> {
    let route = Route::new().at(
        "/mcp",
        post(handle_mcp_request)
            .with(ApiGuard)
            .with(ErrorCapture)
            .with(Timeout),
    );
    TestClient::new(route).default_header("X-Forwarded-For", "127.0.0.1")
}

/// One authenticated JSON-RPC POST with the spec-mandatory headers.
async fn mcp_post<E: Endpoint>(
    cli: &TestClient<E>,
    token: &str,
    body: &Value,
) -> poem::test::TestResponse {
    cli.post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .body_json(body)
        .send()
        .await
}

/// The response body as JSON (`Value::Null` for an empty body).
async fn response_json(resp: poem::test::TestResponse) -> Value {
    let bytes = resp.0.into_body().into_bytes().await.unwrap();
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }
}

/// A synthetic NoSync account through the REST API (the cheap account path:
/// NoSync needs no IMAP configuration). Returns the account id.
async fn create_test_account(email: &str, name: &str) -> u64 {
    setup().await;
    let token = admin_token().await;
    let cli = TestClient::new(build_api_route()).default_header("X-Forwarded-For", "127.0.0.1");

    #[derive(Serialize)]
    struct CreateAccountPayload<'a> {
        email: &'a str,
        enabled: bool,
        account_type: &'a str,
        use_dangerous: bool,
        account_name: &'a str,
    }
    #[derive(Deserialize)]
    struct AccountResp {
        id: u64,
    }

    let resp = cli
        .post("/api/v1/account")
        .header("Authorization", &format!("Bearer {}", token))
        .body_json(&CreateAccountPayload {
            email,
            enabled: false,
            account_type: "NoSync",
            use_dangerous: false,
            account_name: name,
        })
        .send()
        .await;
    resp.assert_status_is_ok();
    let account: AccountResp = resp.json().await.value().deserialize();
    account.id
}

// ── Pure test: the tools/list surface ───────────────────────────────────────

#[test]
fn tools_list_definitions_have_exactly_the_twelve_names() {
    let definitions = tool_definitions();
    assert_eq!(definitions.len(), 12);

    let mut names: Vec<&str> = definitions
        .iter()
        .map(|definition| definition["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    let mut expected = TWELVE_TOOL_NAMES;
    expected.sort_unstable();
    assert_eq!(names, expected);

    for definition in &definitions {
        // Every entry: name + title + description + inputSchema; no
        // outputSchema in v1, no pagination cursor.
        assert!(definition["title"].as_str().is_some());
        assert!(definition["description"].as_str().is_some());
        let schema = &definition["inputSchema"];
        assert_eq!(schema["type"], json!("object"));
        assert_eq!(schema["additionalProperties"], json!(false));
        assert!(definition.get("outputSchema").is_none());
        assert!(definition.get("nextCursor").is_none());
    }
}

// ── Integration: protocol surface ───────────────────────────────────────────

#[tokio::test]
async fn initialize_echoes_protocol_version_and_server_info() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    let resp = cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .body_json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "bichon-mcp-test", "version": "0" },
            },
        }))
        .send()
        .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;

    assert_eq!(body["jsonrpc"], json!("2.0"));
    assert_eq!(body["id"], json!(1));
    assert_eq!(body["result"]["protocolVersion"], json!("2025-06-18"));
    assert_eq!(body["result"]["capabilities"]["tools"]["listChanged"], json!(false));
    assert_eq!(body["result"]["serverInfo"]["name"], json!("bichon-mcp"));
    assert!(body["result"]["serverInfo"]["version"]
        .as_str()
        .is_some_and(|version| !version.is_empty()));
    // Only the tools capability is declared.
    assert!(body["result"]["capabilities"]
        .as_object()
        .is_some_and(|caps| caps.len() == 1 && caps.contains_key("tools")));
}

#[tokio::test]
async fn initialize_with_unsupported_version_returns_latest_supported() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    let resp = cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .body_json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2026-07-28" },
        }))
        .send()
        .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;
    // Unsupported request → the latest supported version (spec's "another
    // supported version" rule).
    assert_eq!(body["result"]["protocolVersion"], json!("2025-06-18"));
}

#[tokio::test]
async fn notification_gets_202_with_empty_body() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    let resp = cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .body_json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        }))
        .send()
        .await;
    resp.assert_status(poem::http::StatusCode::ACCEPTED);
    let body = resp.0.into_body().into_bytes().await.unwrap();
    assert!(body.is_empty(), "a notification must not carry a body");
}

#[tokio::test]
async fn tools_list_returns_the_twelve_tools() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    let resp = cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .header("MCP-Protocol-Version", "2025-06-18")
        .body_json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
        .send()
        .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;

    let tools = body["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 12);
    let mut names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    let mut expected = TWELVE_TOOL_NAMES;
    expected.sort_unstable();
    assert_eq!(names, expected);
    // No pagination on a 12-tool surface.
    assert!(body["result"].get("nextCursor").is_none());
}

#[tokio::test]
async fn unknown_method_returns_method_not_found() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    // `resources/list` and `prompts/list` are honest -32601: only the tools
    // capability is declared.
    for method in ["resources/list", "prompts/list", "server/discover"] {
        let resp = mcp_post(
            &cli,
            &token,
            &json!({ "jsonrpc": "2.0", "id": 3, "method": method }),
        )
        .await;
        resp.assert_status_is_ok();
        let body = response_json(resp).await;
        assert_eq!(body["error"]["code"], json!(-32601), "{method}");
        assert!(body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains(method)));
    }
}

#[tokio::test]
async fn ping_without_protocol_version_header_proceeds() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    // Absent MCP-Protocol-Version on a non-initialize request → assume
    // 2025-03-26 and proceed (spec backwards-compat rule).
    let resp = mcp_post(
        &cli,
        &token,
        &json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" }),
    )
    .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;
    assert_eq!(body["result"], json!({}));
}

#[tokio::test]
async fn malformed_json_returns_parse_error_at_http_200() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    let resp = cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .body("{\"jsonrpc\": \"2.0\", oops")
        .send()
        .await;
    // The transport delivered a message; parsing failed at the protocol
    // layer — HTTP stays 200, the error is the JSON-RPC surface.
    resp.assert_status_is_ok();
    let body = response_json(resp).await;
    assert_eq!(body["jsonrpc"], json!("2.0"));
    assert_eq!(body["id"], Value::Null);
    assert_eq!(body["error"]["code"], json!(-32700));
    assert_eq!(body["error"]["message"], json!("Parse error"));
}

#[tokio::test]
async fn batch_request_is_rejected_with_400() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    let resp = cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .body_json(&json!([
            { "jsonrpc": "2.0", "id": 1, "method": "ping" },
            { "jsonrpc": "2.0", "id": 2, "method": "ping" },
        ]))
        .send()
        .await;
    resp.assert_status(poem::http::StatusCode::BAD_REQUEST);
    let body = response_json(resp).await;
    assert_eq!(body["error"]["code"], json!(-32600));
    assert_eq!(body["error"]["message"], json!("Batch requests are not supported"));
}

#[tokio::test]
async fn unsupported_protocol_version_header_is_rejected() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    let resp = cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .header("MCP-Protocol-Version", "2026-07-28")
        .body_json(&json!({ "jsonrpc": "2.0", "id": 5, "method": "ping" }))
        .send()
        .await;
    resp.assert_status(poem::http::StatusCode::BAD_REQUEST);
    let body = response_json(resp).await;
    assert_eq!(body["error"]["code"], json!(-32600));
    assert_eq!(body["error"]["message"], json!("Unsupported protocol version"));

    // A supported header proceeds.
    let resp = cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .header("MCP-Protocol-Version", "2024-11-05")
        .body_json(&json!({ "jsonrpc": "2.0", "id": 6, "method": "ping" }))
        .send()
        .await;
    resp.assert_status_is_ok();
}

// ── Integration: HTTP-level rejections ──────────────────────────────────────

#[tokio::test]
async fn missing_authorization_returns_401() {
    setup().await;
    let cli = mcp_client();

    let resp = cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .body_json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
        .send()
        .await;
    // ApiGuard rejects before any JSON-RPC parsing (protocol research).
    resp.assert_status(poem::http::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn get_and_delete_on_mcp_return_405() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    // Open risk #1, empirically settled: poem answers 405 for a registered
    // path with a non-matching method (ErrorCapture renders it as its JSON
    // error body — the status is honest, the body is not empty; noted as a
    // deviation from the design's empty-body table entry).
    for method in [poem::http::Method::GET, poem::http::Method::DELETE] {
        let resp = cli
            .request(method, "/mcp")
            .header("Authorization", &format!("Bearer {}", token))
            .send()
            .await;
        resp.assert_status(poem::http::StatusCode::METHOD_NOT_ALLOWED);
    }

    // Without a token, ApiGuard runs first: 401, not 405.
    let resp = cli
        .request(poem::http::Method::GET, "/mcp")
        .send()
        .await;
    resp.assert_status(poem::http::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn bad_accept_returns_406_and_bad_content_type_returns_415() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });

    // Accept without both mandatory media types.
    let resp = cli
        .post("/mcp")
        .header("Accept", "text/plain")
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .body_json(&body)
        .send()
        .await;
    resp.assert_status(poem::http::StatusCode::NOT_ACCEPTABLE);
    let bytes = resp.0.into_body().into_bytes().await.unwrap();
    assert!(bytes.is_empty(), "406 is an HTTP-level rejection: empty body");

    // Missing Accept entirely.
    let resp = cli
        .post("/mcp")
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .body_json(&body)
        .send()
        .await;
    resp.assert_status(poem::http::StatusCode::NOT_ACCEPTABLE);

    // Content-Type that is not JSON.
    let resp = cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "text/plain")
        .header("Authorization", &format!("Bearer {}", token))
        .body_json(&body)
        .send()
        .await;
    resp.assert_status(poem::http::StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let bytes = resp.0.into_body().into_bytes().await.unwrap();
    assert!(bytes.is_empty(), "415 is an HTTP-level rejection: empty body");
}

// ── Integration: tool surface ───────────────────────────────────────────────

#[tokio::test]
async fn list_accounts_returns_no_credential_keys() {
    setup().await;
    let account_id = create_test_account("mcp-list-accounts@example.test", "MCP List Test").await;
    let token = admin_token().await;
    let cli = mcp_client();

    let resp = mcp_post(
        &cli,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "list_accounts", "arguments": {} },
        }),
    )
    .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;

    assert_eq!(body["result"]["isError"], json!(false));
    let accounts = body["result"]["structuredContent"]
        .as_array()
        .expect("list_accounts returns an array");
    assert!(
        accounts.iter().any(|account| account["id"] == json!(account_id)),
        "the freshly created account must be visible"
    );

    // The minimal projection carries id/email/name/auth_type/account_type/
    // kind — and nothing from AccountResp/ImapConfig. Credential-shaped keys
    // are checked by exact name (`auth_type` is a sanctioned enum field and
    // must not trip a substring match).
    fn assert_no_credential_keys(value: &Value) {
        const FORBIDDEN: [&str; 7] = [
            "password",
            "auth",
            "imap",
            "login_name",
            "pgp_key",
            "download_rules",
            "secret",
        ];
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    assert!(
                        !FORBIDDEN.contains(&key.as_str()),
                        "credential-shaped key leaked: {key}"
                    );
                    assert_no_credential_keys(value);
                }
            }
            Value::Array(items) => {
                for item in items {
                    assert_no_credential_keys(item);
                }
            }
            _ => {}
        }
    }
    assert_no_credential_keys(&body["result"]["structuredContent"]);

    // The sanctioned minimal fields are present.
    let first = &accounts[0];
    for field in ["id", "email", "name", "auth_type", "account_type"] {
        assert!(first.get(field).is_some(), "minimal projection lost {field}");
    }
}

#[tokio::test]
async fn unknown_argument_property_is_rejected_with_accepted_list() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    let resp = mcp_post(
        &cli,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "search_emails", "arguments": { "bogus_property": 1 } },
        }),
    )
    .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;
    // -32602 with serde's "expected one of …" listing (audit-friendly).
    assert_eq!(body["error"]["code"], json!(-32602));
    assert!(body["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("expected one of")));
}

#[tokio::test]
async fn unknown_tool_name_is_rejected() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    let resp = mcp_post(
        &cli,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "delete_everything", "arguments": {} },
        }),
    )
    .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;
    assert_eq!(body["error"]["code"], json!(-32602));
    assert!(body["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("delete_everything")));
}

#[tokio::test]
async fn search_emails_minimal_args_return_an_empty_page() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    let resp = mcp_post(
        &cli,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "search_emails", "arguments": {} },
        }),
    )
    .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;
    assert_eq!(body["result"]["isError"], json!(false));
    let structured = &body["result"]["structuredContent"];
    assert_eq!(structured["total_items"], json!(0));
    assert_eq!(structured["items"], json!([]));
    // The identical JSON is mirrored into the text block (spec backwards
    // compat).
    assert_eq!(
        body["result"]["content"][0]["text"],
        json!(structured.to_string())
    );
}

#[tokio::test]
async fn search_page_size_over_cap_is_a_business_error() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    // Core's `EmailSearchRequest::validate` rejects page_size > 500: a
    // business failure (isError result), never a JSON-RPC error.
    let resp = mcp_post(
        &cli,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "search_emails", "arguments": { "page_size": 501 } },
        }),
    )
    .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;
    assert!(body.get("error").is_none(), "must stay a tool result");
    assert_eq!(body["result"]["isError"], json!(true));
}

#[tokio::test]
async fn analytics_argument_validation() {
    setup().await;
    let token = admin_token().await;
    let cli = mcp_client();

    // Unknown metric name: schema enum → -32602.
    let resp = mcp_post(
        &cli,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "run_analytics_query",
                "arguments": { "metrics": ["message_counts"] },
            },
        }),
    )
    .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;
    assert_eq!(body["error"]["code"], json!(-32602));

    // Empty metrics list: minItems 1 enforced engine-side.
    let resp = mcp_post(
        &cli,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "run_analytics_query",
                "arguments": { "metrics": [] },
            },
        }),
    )
    .await;
    let body = response_json(resp).await;
    assert_eq!(body["error"]["code"], json!(-32602));

    // limit over the 1000 cap: argument-level -32602 with the bound named.
    let resp = mcp_post(
        &cli,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "run_analytics_query",
                "arguments": { "metrics": ["message_count"], "limit": 1001 },
            },
        }),
    )
    .await;
    let body = response_json(resp).await;
    assert_eq!(body["error"]["code"], json!(-32602));
    assert!(body["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("1000")));

    // interval_ms out of range: argument-level -32602.
    let resp = mcp_post(
        &cli,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "run_analytics_query",
                "arguments": {
                    "metrics": ["messages_per_period"],
                    "interval_ms": 30_000,
                },
            },
        }),
    )
    .await;
    let body = response_json(resp).await;
    assert_eq!(body["error"]["code"], json!(-32602));

    // A valid admin query over the (empty) test archive succeeds with zero
    // values — the aggregation pipeline runs end to end.
    let resp = mcp_post(
        &cli,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "run_analytics_query",
                "arguments": { "metrics": ["message_count", "size_stats", "top_senders"] },
            },
        }),
    )
    .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;
    assert_eq!(body["result"]["isError"], json!(false));
    let structured = &body["result"]["structuredContent"];
    assert_eq!(structured["message_count"], json!(0));
    assert_eq!(structured["size_stats"]["count"], json!(0));
    assert_eq!(structured["top_senders"], json!([]));
}

#[tokio::test]
async fn scoped_user_analytics_rejects_out_of_scope_accounts() {
    setup().await;
    // Account A: the only account the scoped user may aggregate.
    let account_id = create_test_account("mcp-scope-a@example.test", "MCP Scope A").await;

    // A synthetic user: member globally (login access only), account viewer
    // on account A (data:read on exactly one account).
    let admin_token = admin_token().await;
    let admin_cli =
        TestClient::new(build_api_route()).default_header("X-Forwarded-For", "127.0.0.1");

    #[derive(Serialize)]
    struct CreateUserPayload {
        username: String,
        email: String,
        password: String,
        global_roles: Vec<u64>,
        account_access_map: BTreeMap<u64, u64>,
    }
    #[derive(Deserialize)]
    struct UserView {
        id: u64,
    }

    let mut account_access_map = BTreeMap::new();
    account_access_map.insert(account_id, DEFAULT_ACCOUNT_VIEWER_ROLE_ID);
    let resp = admin_cli
        .post("/api/v1/users")
        .header("Authorization", &format!("Bearer {}", admin_token))
        .body_json(&CreateUserPayload {
            username: "mcp-scope-user".into(),
            email: "mcp-scope-user@example.test".into(),
            password: "mcp-scope-password".into(),
            global_roles: vec![DEFAULT_MEMBER_ROLE_ID],
            account_access_map,
        })
        .send()
        .await;
    resp.assert_status_is_ok();
    let user: UserView = resp.json().await.value().deserialize();
    assert!(user.id > 0);

    // Log in as the scoped user. A distinct forwarded IP keeps this login in
    // its own rate-limit bucket (the login limiter is per-IP).
    #[derive(Serialize)]
    struct LoginPayload<'a> {
        username: &'a str,
        password: &'a str,
    }
    #[derive(Deserialize)]
    struct LoginResult {
        success: bool,
        access_token: Option<String>,
    }
    let login_route = poem::Route::new()
        .at("/api/login", poem::post(crate::rest::public::login::login));
    let scoped_cli = TestClient::new(login_route)
        .default_header("X-Forwarded-For", "10.87.0.1");
    let resp = scoped_cli
        .post("/api/login")
        .body_json(&LoginPayload {
            username: "mcp-scope-user",
            password: "mcp-scope-password",
        })
        .send()
        .await;
    resp.assert_status_is_ok();
    let login: LoginResult = resp.json().await.value().deserialize();
    assert!(login.success, "scoped user login must succeed");
    let token = login.access_token.expect("access_token");

    // The scoped user's analytics scope is {account A}. Requesting any other
    // account is an auditable rejection — never a silent narrowing.
    let mcp_cli = TestClient::new(
        Route::new().at(
            "/mcp",
            post(handle_mcp_request)
                .with(ApiGuard)
                .with(ErrorCapture)
                .with(Timeout),
        ),
    )
    .default_header("X-Forwarded-For", "10.87.0.1");
    let resp = mcp_cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .body_json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "run_analytics_query",
                "arguments": {
                    "metrics": ["message_count"],
                    "query": { "account_ids": [999_999] },
                },
            },
        }))
        .send()
        .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;
    assert!(body.get("error").is_none(), "scope rejection is a tool result");
    assert_eq!(body["result"]["isError"], json!(true));
    assert!(body["result"]["content"][0]["text"]
        .as_str()
        .is_some_and(|text| text.contains("no permission for account(s): 999999")));

    // Requesting account A itself is inside the scope: zero messages on the
    // empty test archive, but no rejection.
    let resp = mcp_cli
        .post("/mcp")
        .header("Accept", JSON_AND_SSE)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {}", token))
        .body_json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "run_analytics_query",
                "arguments": {
                    "metrics": ["message_count"],
                    "query": { "account_ids": [account_id] },
                },
            },
        }))
        .send()
        .await;
    resp.assert_status_is_ok();
    let body = response_json(resp).await;
    assert_eq!(body["result"]["isError"], json!(false));
    assert_eq!(body["result"]["structuredContent"]["message_count"], json!(0));
}