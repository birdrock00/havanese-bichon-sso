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

//! The 12 MCP tools: static definitions (name/title/description/inputSchema),
//! argument structs (`deny_unknown_fields`), per-tool core call chains with
//! RBAC, and output projections.
//!
//! Error-surface split (protocol research): business failures — permission,
//! not found, invalid tool arguments that core validates — become `isError:
//! true` text results and keep JSON-RPC valid; argument-shape failures
//! (unknown properties, wrong types) and server faults become JSON-RPC
//! `-32602` / `-32603` errors.

use std::collections::HashSet;

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use bichon_core::{
    account::{
        access::{load_readable, load_readable_with_access, search_scope},
        migration::AccountModel,
        payload::filter_accessible_accounts,
    },
    common::auth::ClientContext,
    error::{code::ErrorCode, BichonError},
    ext::event_bus::{emit, Event},
    mailbox::list::get_account_mailboxes,
    message::{
        attachment::retrieve_attachment_content,
        content::retrieve_email_content,
        list::get_thread_messages,
        search::{
            contacts_in_scope, search_attachment_scoped, search_messages_scoped,
            AttachmentSearchFilter, AttachmentSearchRequest, EmailSearchFilter,
            EmailSearchRequest, SortBy,
        },
    },
    store::{
        envelope::Envelope,
        tantivy::{
            attachment::ATTACHMENT_MANAGER,
            envelope::ENVELOPE_MANAGER,
            model::AttachmentModel,
        },
    },
    users::permissions::Permission,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::analytics;
use super::rpc::RpcError;

/// Image attachments up to this size are returned as an inline image content
/// block; larger or non-image attachments get metadata plus a REST download
/// pointer (design §C.5 — keeps JSON-RPC bodies sane over application/json).
const INLINE_IMAGE_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Default and maximum page size for the paginated tools. Core enforces the
/// same cap for the search tools (`EmailSearchRequest::validate`); the thread
/// tool enforces it here because its core path takes page/page_size as-is.
const PAGE_SIZE_CAP: u64 = 500;

/// Dispatch one `tools/call` by name. Unknown tool names are a `-32602`
/// invalid-params error (protocol research), not an `isError` result.
pub async fn call_tool(
    context: &ClientContext,
    name: &str,
    arguments: Value,
) -> Result<Value, RpcError> {
    match name {
        "search_emails" => {
            let args = parse_args::<SearchEmailsArgs>(arguments)?;
            search_emails(context, args).await
        }
        "get_email_content" => {
            let args = parse_args::<GetEmailContentArgs>(arguments)?;
            get_email_content(context, args).await
        }
        "get_thread" => {
            let args = parse_args::<GetThreadArgs>(arguments)?;
            get_thread(context, args).await
        }
        "search_attachments" => {
            let args = parse_args::<SearchAttachmentsArgs>(arguments)?;
            search_attachments(context, args).await
        }
        "get_attachment" => {
            let args = parse_args::<GetAttachmentArgs>(arguments)?;
            get_attachment(context, args).await
        }
        "get_envelope" => {
            let args = parse_args::<GetEnvelopeArgs>(arguments)?;
            get_envelope(context, args).await
        }
        "list_accounts" => {
            let args = parse_args::<EmptyArgs>(arguments)?;
            list_accounts(context, args).await
        }
        "list_mailboxes" => {
            let args = parse_args::<ListMailboxesArgs>(arguments)?;
            list_mailboxes(context, args).await
        }
        "get_account_stats" => {
            let args = parse_args::<GetAccountStatsArgs>(arguments)?;
            get_account_stats(context, args).await
        }
        "run_analytics_query" => {
            let args = parse_args::<analytics::AnalyticsArgs>(arguments)?;
            analytics::run_analytics_query(context, args)
        }
        "list_tags" => {
            let args = parse_args::<EmptyArgs>(arguments)?;
            list_tags(context, args).await
        }
        "list_contacts" => {
            let args = parse_args::<ListContactsArgs>(arguments)?;
            list_contacts(context, args).await
        }
        other => Err(RpcError::invalid_params(format!(
            "Unknown tool: {other}"
        ))),
    }
}

fn parse_args<T: serde::de::DeserializeOwned>(arguments: Value) -> Result<T, RpcError> {
    serde_json::from_value(arguments).map_err(|error| {
        // serde's `deny_unknown_fields` message already lists the accepted
        // properties, which is what the audit trail wants to see.
        RpcError::invalid_params(format!("Invalid arguments: {error}"))
    })
}

/// The two surfaces a core failure can take: a business error the caller sees
/// as an `isError: true` tool result, or a server fault (`InternalError`)
/// that aborts the call as JSON-RPC `-32603`.
enum ToolFailure {
    Business(String),
    Fault(RpcError),
}

fn classify_core_error(error: BichonError) -> ToolFailure {
    if error.code() == ErrorCode::InternalError {
        ToolFailure::Fault(RpcError::internal(error.to_string()))
    } else {
        ToolFailure::Business(error.to_string())
    }
}

/// Run a core call: pass the value through, turn a business error into an
/// `isError` result, and turn an internal fault into `-32603`.
macro_rules! core_call {
    ($expr:expr) => {
        match $expr {
            Ok(value) => value,
            Err(error) => match classify_core_error(error) {
                ToolFailure::Business(message) => return Ok(is_error_result(message)),
                ToolFailure::Fault(rpc_error) => return Err(rpc_error),
            },
        }
    };
}

/// A list-shaped tool result: the JSON in `structuredContent`, mirrored into
/// a text block (the spec's backwards-compat rule).
pub(crate) fn structured_result(structured: Value) -> Value {
    json!({
        "content": [{"type": "text", "text": structured.to_string()}],
        "isError": false,
        "structuredContent": structured,
    })
}

/// A business failure surfaced as a tool result (never a JSON-RPC error).
pub(crate) fn is_error_result(message: impl Into<String>) -> Value {
    json!({
        "content": [{"type": "text", "text": message.into()}],
        "isError": true,
    })
}

// ── Argument structs ────────────────────────────────────────────────────────
// All `deny_unknown_fields`: an unknown property is a `-32602` with serde's
// "expected one of …" listing, never a silently-ignored field.

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchEmailsArgs {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    since: Option<i64>,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default)]
    account_ids: Option<Vec<u64>>,
    #[serde(default)]
    mailbox_ids: Option<Vec<u64>>,
    #[serde(default)]
    has_attachment: Option<bool>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    page: Option<u64>,
    #[serde(default)]
    page_size: Option<u64>,
    #[serde(default)]
    sort_by: Option<ToolSortBy>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetEmailContentArgs {
    account_id: u64,
    envelope_id: String,
    #[serde(default)]
    include_html: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetThreadArgs {
    account_id: u64,
    thread_id: String,
    #[serde(default)]
    page: Option<u64>,
    #[serde(default)]
    page_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchAttachmentsArgs {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    since: Option<i64>,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default)]
    account_ids: Option<Vec<u64>>,
    #[serde(default)]
    mailbox_ids: Option<Vec<u64>>,
    #[serde(default)]
    min_size: Option<u64>,
    #[serde(default)]
    max_size: Option<u64>,
    #[serde(default)]
    attachment_name: Option<String>,
    #[serde(default)]
    attachment_extension: Option<String>,
    #[serde(default)]
    attachment_category: Option<String>,
    #[serde(default)]
    page: Option<u64>,
    #[serde(default)]
    page_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetAttachmentArgs {
    account_id: u64,
    envelope_id: String,
    content_hash: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetEnvelopeArgs {
    account_id: u64,
    envelope_id: String,
}

/// The empty-argument tools (`list_accounts`, `list_tags`) still reject any
/// property: `deny_unknown_fields` on a field-less struct rejects everything.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArgs {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListMailboxesArgs {
    account_id: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetAccountStatsArgs {
    account_id: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListContactsArgs {
    #[serde(default)]
    limit: Option<u64>,
}

/// The tool-level sort names (lowercase, per the input schema), mapped onto
/// core's `SortBy`. An unknown value fails deserialization → `-32602`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
enum ToolSortBy {
    #[serde(rename = "date")]
    Date,
    #[serde(rename = "size")]
    Size,
    #[serde(rename = "internal_date")]
    InternalDate,
    #[serde(rename = "ingest_at")]
    IngestAt,
    #[serde(rename = "relevance")]
    Relevance,
}

impl From<ToolSortBy> for SortBy {
    fn from(sort: ToolSortBy) -> Self {
        match sort {
            ToolSortBy::Date => SortBy::DATE,
            ToolSortBy::Size => SortBy::SIZE,
            ToolSortBy::InternalDate => SortBy::InternalDate,
            ToolSortBy::IngestAt => SortBy::IngestAt,
            ToolSortBy::Relevance => SortBy::Relevance,
        }
    }
}

// ── Output projections ──────────────────────────────────────────────────────

/// The list projection shared by `search_emails` and `get_thread`: message
/// metadata without bodies, wire-level identifiers (uid/imap_uid), preview,
/// cc/bcc, content_hash, thread_id and the ingest timestamps — bodies come
/// via `get_email_content`, the rest via `get_envelope`.
#[derive(Serialize)]
struct EnvelopeItem {
    id: String,
    subject: String,
    from: String,
    to: Vec<String>,
    date: i64,
    size: u64,
    account_id: u64,
    mailbox_name: Option<String>,
    attachment_count: u64,
    tags: Option<Vec<String>>,
}

impl EnvelopeItem {
    fn from_envelope(envelope: &Envelope) -> Self {
        Self {
            id: envelope.id.clone(),
            subject: envelope.subject.clone(),
            from: envelope.from.clone(),
            to: envelope.to.clone(),
            date: envelope.date,
            size: u64::from(envelope.size),
            account_id: envelope.account_id,
            mailbox_name: envelope.mailbox_name.clone(),
            attachment_count: envelope.attachment_count as u64,
            tags: envelope.tags.clone(),
        }
    }
}

/// `get_envelope`'s projection: the list item plus the single-message context
/// fields. Dropped: preview (redundant with `get_email_content`), uid /
/// imap_uid / content_hash, cleanup_moved (internal), account_email /
/// account_name / from_name / wire_from (redundant with `list_accounts`).
#[derive(Serialize)]
struct EnvelopeItemFull {
    #[serde(flatten)]
    base: EnvelopeItem,
    thread_id: String,
    message_id: String,
    cc: Vec<String>,
    bcc: Vec<String>,
}

impl EnvelopeItemFull {
    fn from_envelope(envelope: &Envelope) -> Self {
        Self {
            base: EnvelopeItem::from_envelope(envelope),
            thread_id: envelope.thread_id.clone(),
            message_id: envelope.message_id.clone(),
            cc: envelope.cc.clone(),
            bcc: envelope.bcc.clone(),
        }
    }
}

/// `search_attachments`' item projection. Dropped: text (extracted OCR/full
/// text — retrieve via `get_attachment` on the parent), shard_id (storage
/// internals), wire_from / from_name (wire details), is_ocr / is_indexed /
/// page_count / auto_tags (indexing internals), content_hash (obtainable via
/// `get_email_content`'s attachment metadata), account_email / mailbox_id /
/// ingest_at. `is_message` is kept: it distinguishes MIME message attachments.
#[derive(Serialize)]
struct AttachmentItem {
    id: String,
    envelope_id: String,
    account_id: u64,
    name: Option<String>,
    size: u64,
    content_type: String,
    category: String,
    ext: Option<String>,
    date: i64,
    subject: String,
    mailbox_name: Option<String>,
    tags: Option<Vec<String>>,
    is_message: bool,
}

impl From<&AttachmentModel> for AttachmentItem {
    fn from(attachment: &AttachmentModel) -> Self {
        Self {
            id: attachment.id.clone(),
            envelope_id: attachment.envelope_id.clone(),
            account_id: attachment.account_id,
            name: attachment.name.clone(),
            size: attachment.size,
            content_type: attachment.content_type.clone(),
            category: attachment.category.clone(),
            ext: attachment.ext.clone(),
            date: attachment.date,
            subject: attachment.subject.clone(),
            mailbox_name: attachment.mailbox_name.clone(),
            tags: attachment.tags.clone(),
            is_message: attachment.is_message,
        }
    }
}

// ── 1. search_emails ────────────────────────────────────────────────────────

async fn search_emails(
    context: &ClientContext,
    args: SearchEmailsArgs,
) -> Result<Value, RpcError> {
    // The audit text is the trimmed search term; the filter keeps the
    // original (mirrors the REST handler).
    let audit_text = args.text.clone().unwrap_or_default();
    let audit_text = audit_text.trim().to_string();

    let requested_ids: Option<HashSet<u64>> =
        args.account_ids.map(|ids| ids.into_iter().collect());
    let scope = core_call!(search_scope(context, requested_ids.as_ref()));

    let filter = EmailSearchFilter {
        text: args.text,
        subject: args.subject,
        from: args.from,
        to: args.to,
        since: args.since,
        before: args.before,
        account_ids: requested_ids,
        mailbox_ids: args.mailbox_ids.map(|ids| ids.into_iter().collect()),
        has_attachment: args.has_attachment,
        tags: args.tags.map(|tags| tags.into_iter().collect()),
        ..Default::default()
    };
    let request = EmailSearchRequest {
        filter,
        page: args.page.unwrap_or(1),
        page_size: args.page_size.unwrap_or(20),
        sort_by: args.sort_by.map(SortBy::from),
        desc: None,
    };
    // Core validates page > 0 and page_size <= 500 (InvalidParameter → an
    // `isError` result, per the error-surface split above).
    let page = core_call!(search_messages_scoped(scope, request));

    if !audit_text.is_empty() {
        emit(Event::SearchPerformed {
            query: audit_text,
            user: context.user.username.clone(),
        });
    }

    let items: Vec<Value> = page
        .items
        .iter()
        .map(|envelope| json!(EnvelopeItem::from_envelope(envelope)))
        .collect();
    Ok(structured_result(json!({
        "current_page": page.current_page,
        "page_size": page.page_size,
        "total_items": page.total_items,
        "total_pages": page.total_pages,
        "items": items,
    })))
}

// ── 2. get_email_content ────────────────────────────────────────────────────

async fn get_email_content(
    context: &ClientContext,
    args: GetEmailContentArgs,
) -> Result<Value, RpcError> {
    let envelope_id = args.envelope_id.trim().to_string();
    // Direct DATA_READ, or a view whose filter covers this message. The view
    // (when there is one) goes into the audit record: "who read this" is not
    // auditable without "under which delegation".
    let (envelope, via_view) =
        core_call!(load_readable_with_access(context, args.account_id, &envelope_id));
    // block_remote = true always in v1 (privacy/safety default — the same
    // stripping the REST preview path does by default).
    let content = core_call!(retrieve_email_content(
        args.account_id,
        envelope_id.clone(),
        true
    )
    .await);

    if let Some(ip) = context.ip_addr {
        emit(Event::EmailViewed {
            email_id: envelope_id.clone(),
            user: context.user.username.clone(),
            ip,
            account_id: args.account_id,
            mailbox_id: envelope.mailbox_id,
            subject: Some(envelope.subject.clone()),
            via_view,
        });
    }

    // The text block carries the message text; `structuredContent` carries
    // the projection. Per-attachment OCR internals (extracted_text /
    // extracted_page_count / extracted_is_ocr) and wire details
    // (content_id / raw_content_hash) are dropped — the attachment itself is
    // retrievable via `get_attachment`.
    let attachments: Vec<Value> = content
        .attachments
        .unwrap_or_default()
        .iter()
        .map(|attachment| {
            json!({
                "file_type": attachment.file_type,
                "inline": attachment.inline,
                "filename": attachment.filename,
                "size": attachment.size,
                "content_hash": attachment.content_hash,
                "is_message": attachment.is_message,
            })
        })
        .collect();
    let mut structured = serde_json::Map::new();
    structured.insert("text".into(), json!(content.text));
    if args.include_html.unwrap_or(false) {
        // Omitted entirely when include_html is false (design §C.2).
        structured.insert("html".into(), json!(content.html));
    }
    structured.insert("attachments".into(), json!(attachments));
    structured.insert("has_remote_content".into(), json!(content.has_remote_content));

    let text_block = content
        .text
        .or(content.html)
        .unwrap_or_default();
    Ok(json!({
        "content": [{"type": "text", "text": text_block}],
        "isError": false,
        "structuredContent": Value::Object(structured),
    }))
}

// ── 3. get_thread ───────────────────────────────────────────────────────────

async fn get_thread(context: &ClientContext, args: GetThreadArgs) -> Result<Value, RpcError> {
    // A view reads matching messages, not whole threads: expanding a thread
    // would list siblings outside the view's filter. Refuse instead of
    // leaking or lying — wording copied from the REST handler.
    if !context.has_permission(Some(args.account_id), Permission::DATA_READ) {
        return Ok(is_error_result(
            "Access denied: the thread view is not available through a view account; use search instead",
        ));
    }
    // Core's thread path takes page/page_size as-is; the cap is enforced
    // tool-side (design §C.3 / open risk #6).
    let page = args.page.unwrap_or(1);
    let page_size = args.page_size.unwrap_or(50);
    if page == 0 {
        return Ok(is_error_result("page must be greater than 0"));
    }
    if page_size > PAGE_SIZE_CAP {
        return Ok(is_error_result(format!(
            "The page_size exceeds the maximum allowed limit of {PAGE_SIZE_CAP}."
        )));
    }

    let thread_id = args.thread_id.trim().to_string();
    let page_result = core_call!(get_thread_messages(
        args.account_id,
        &thread_id,
        page,
        page_size
    ));

    let items: Vec<Value> = page_result
        .items
        .iter()
        .map(|envelope| json!(EnvelopeItem::from_envelope(envelope)))
        .collect();
    Ok(structured_result(json!({
        "current_page": page_result.current_page,
        "page_size": page_result.page_size,
        "total_items": page_result.total_items,
        "total_pages": page_result.total_pages,
        "items": items,
    })))
}

// ── 4. search_attachments ───────────────────────────────────────────────────

async fn search_attachments(
    context: &ClientContext,
    args: SearchAttachmentsArgs,
) -> Result<Value, RpcError> {
    let requested_ids: Option<HashSet<u64>> =
        args.account_ids.map(|ids| ids.into_iter().collect());
    let scope = core_call!(search_scope(context, requested_ids.as_ref()));

    let filter = AttachmentSearchFilter {
        text: args.text,
        subject: args.subject,
        from: args.from,
        since: args.since,
        before: args.before,
        account_ids: requested_ids,
        mailbox_ids: args.mailbox_ids.map(|ids| ids.into_iter().collect()),
        min_size: args.min_size,
        max_size: args.max_size,
        attachment_name: args.attachment_name,
        attachment_extension: args.attachment_extension,
        attachment_category: args.attachment_category,
        ..Default::default()
    };
    let request = AttachmentSearchRequest {
        filter,
        page: args.page.unwrap_or(1),
        page_size: args.page_size.unwrap_or(20),
        sort_by: None,
        desc: None,
    };
    let page = core_call!(search_attachment_scoped(scope, request));

    let items: Vec<Value> = page
        .items
        .iter()
        .map(|attachment| json!(AttachmentItem::from(attachment)))
        .collect();
    Ok(structured_result(json!({
        "current_page": page.current_page,
        "page_size": page.page_size,
        "total_items": page.total_items,
        "total_pages": page.total_pages,
        "items": items,
    })))
}

// ── 5. get_attachment ───────────────────────────────────────────────────────

async fn get_attachment(
    context: &ClientContext,
    args: GetAttachmentArgs,
) -> Result<Value, RpcError> {
    let account_id = args.account_id;
    let envelope_id = args.envelope_id.trim().to_string();
    let content_hash = args.content_hash.trim().to_string();

    // Metadata half (REST `get_attachment` pattern): direct DATA_READ only.
    core_call!(context.require_permission(
        Some(account_id),
        Permission::DATA_READ
    ));
    let attachment =
        core_call!(ATTACHMENT_MANAGER.get_attachment_by_id(account_id, &content_hash));
    let Some(attachment) = attachment else {
        return Ok(is_error_result("attachment not found"));
    };

    // Content half: the parent envelope's readability (direct-or-view), then
    // the bytes, then the audit event — mirroring the REST download handler.
    let (_, via_view) =
        core_call!(load_readable_with_access(context, account_id, &envelope_id));
    let meta = attachment_meta_for_audit(account_id, &envelope_id, &content_hash);
    let reader = core_call!(retrieve_attachment_content(
        account_id,
        envelope_id.clone(),
        &content_hash
    ));
    emit(Event::AttachmentDownloaded {
        email_id: envelope_id.clone(),
        content_hash: content_hash.clone(),
        user: context.user.username.clone(),
        account_id,
        mailbox_id: meta.mailbox_id,
        filename: meta.filename,
        size: meta.size,
        ext: meta.ext,
        parent_content_hash: meta.parent_content_hash,
        via_view,
    });
    let data = reader.into_inner();

    let metadata = json!({
        "id": attachment.id,
        "name": attachment.name,
        "size": attachment.size,
        "content_type": attachment.content_type,
        "category": attachment.category,
        "ext": attachment.ext,
        "envelope_id": attachment.envelope_id,
        "account_id": attachment.account_id,
        "date": attachment.date,
    });
    let is_image = attachment.content_type.starts_with("image/");
    if is_image && data.len() as u64 <= INLINE_IMAGE_MAX_BYTES {
        Ok(json!({
            "content": [
                {
                    "type": "image",
                    "data": BASE64_STANDARD.encode(&data),
                    "mimeType": attachment.content_type,
                },
                {"type": "text", "text": metadata.to_string()},
            ],
            "isError": false,
            "structuredContent": metadata,
        }))
    } else {
        // No bytes on the JSON-RPC path: point the client at the binary REST
        // download (route verified against `MessageApi::download_attachment`).
        Ok(json!({
            "content": [{
                "type": "text",
                "text": format!(
                    "{metadata}\nDownload via REST: GET /api/v1/download-attachment/{account_id}/{envelope_id}?content_hash={content_hash}"
                ),
            }],
            "isError": false,
        }))
    }
}

// ── 6. get_envelope ─────────────────────────────────────────────────────────

async fn get_envelope(context: &ClientContext, args: GetEnvelopeArgs) -> Result<Value, RpcError> {
    let envelope_id = args.envelope_id.trim().to_string();
    let envelope = core_call!(load_readable(context, args.account_id, &envelope_id));
    Ok(structured_result(json!(EnvelopeItemFull::from_envelope(
        &envelope
    ))))
}

// ── 7. list_accounts ────────────────────────────────────────────────────────

async fn list_accounts(
    context: &ClientContext,
    _args: EmptyArgs,
) -> Result<Value, RpcError> {
    // The minimal projection (REST `minimal_accounts_list` is the template):
    // `MinimalAccount` carries exactly id/email/name/auth_type/account_type/
    // kind. Nothing from `AccountResp`/`ImapConfig` — no imap host/port, no
    // AuthConfig, no password blob, no login_name, no pgp_key, no download
    // rules — ever reaches this output.
    let accounts = core_call!(AccountModel::minimal_list(false));
    let visible = if context.user.is_admin() {
        accounts
    } else {
        let authorized_ids: Vec<u64> = context.user.account_access_map.keys().cloned().collect();
        filter_accessible_accounts(&accounts, &authorized_ids)
    };
    Ok(structured_result(json!(visible)))
}

// ── 8. list_mailboxes ───────────────────────────────────────────────────────

async fn list_mailboxes(
    context: &ClientContext,
    args: ListMailboxesArgs,
) -> Result<Value, RpcError> {
    core_call!(context.require_permission(
        Some(args.account_id),
        Permission::ACCOUNT_READ_DETAILS
    ));
    // remote = false always: the live-IMAP path has no place in the MCP tool
    // (and errors with InvalidParameter for non-IMAP accounts anyway).
    let response = core_call!(get_account_mailboxes(args.account_id, false).await);

    // IMAP-protocol internals (delimiter, unseen, uid_next, uid_validity,
    // highest_uid) are dropped; id/name/exists/attributes is what an
    // assistant needs.
    let mailboxes: Vec<Value> = response
        .mailboxes
        .iter()
        .map(|mailbox| {
            json!({
                "id": mailbox.id,
                "name": mailbox.name,
                "exists": mailbox.exists,
                "attributes": mailbox.attributes,
            })
        })
        .collect();

    if response.status == "error" {
        return Ok(is_error_result(
            response
                .error
                .unwrap_or_else(|| "The mailbox list could not be fetched".to_string()),
        ));
    }

    let mut structured = json!({
        "status": response.status,
        "mailboxes": mailboxes,
    });
    if let Some(error) = response.error {
        structured["error"] = json!(error);
    }
    Ok(structured_result(structured))
}

// ── 9. get_account_stats ────────────────────────────────────────────────────

async fn get_account_stats(
    context: &ClientContext,
    args: GetAccountStatsArgs,
) -> Result<Value, RpcError> {
    core_call!(AccountModel::check_account_exists(args.account_id));
    core_call!(context.require_permission(
        Some(args.account_id),
        Permission::ACCOUNT_READ_DETAILS
    ));
    let stats = core_call!(ENVELOPE_MANAGER.get_account_stats(args.account_id));
    Ok(structured_result(json!({
        "total_count": stats.total_count,
        "total_size": stats.total_size,
    })))
}

// ── 11. list_tags ───────────────────────────────────────────────────────────

async fn list_tags(context: &ClientContext, _args: EmptyArgs) -> Result<Value, RpcError> {
    // Message tags only (the attachment-tag variant is deliberately out of
    // scope — design §C.11). Views expand into their sources with filters
    // included, exactly like the REST tag facet.
    let scope = core_call!(search_scope(context, None));
    let mut tags = core_call!(ENVELOPE_MANAGER.get_all_tags_scoped(scope.as_deref()));
    // Count descending; the tag name breaks ties so the order is stable
    // between calls.
    tags.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
    Ok(structured_result(json!(tags)))
}

// ── 12. list_contacts ───────────────────────────────────────────────────────

const CONTACTS_LIMIT_CAP: u64 = 5000;

async fn list_contacts(context: &ClientContext, args: ListContactsArgs) -> Result<Value, RpcError> {
    let limit = args.limit.unwrap_or(CONTACTS_LIMIT_CAP);
    if limit > CONTACTS_LIMIT_CAP {
        return Err(RpcError::invalid_params(format!(
            "limit exceeds the maximum of {CONTACTS_LIMIT_CAP}"
        )));
    }
    // Address-only view (never display names harvested from arbitrary
    // senders): `contacts_in_scope` is the variant core documents as "what
    // the MCP tool exposes".
    let contacts = core_call!(contacts_in_scope(context));
    let mut addresses: Vec<String> = contacts.into_iter().collect();
    // Case-insensitive sort, matching the contact-suggestions endpoint's
    // stable ordering.
    addresses.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
    let truncated = addresses.len() as u64 > limit;
    addresses.truncate(limit as usize);
    Ok(structured_result(json!({
        "contacts": addresses,
        "truncated": truncated,
    })))
}

// ── Audit metadata helper (copied from the REST download handler) ───────────

/// Attachment metadata captured for the audit trail.
struct AttachmentAuditMeta {
    mailbox_id: u64,
    filename: Option<String>,
    size: Option<u64>,
    ext: Option<String>,
    parent_content_hash: Option<String>,
}

impl Default for AttachmentAuditMeta {
    fn default() -> Self {
        Self {
            mailbox_id: 0,
            filename: None,
            size: None,
            ext: None,
            parent_content_hash: None,
        }
    }
}

/// Resolves attachment display metadata (name, size, extension) and the
/// parent envelope's mailbox/content hash, for the audit trail. Best-effort:
/// failures degrade to defaults rather than failing the download. Copied
/// from `rest::api::message::attachment_meta_for_audit` so the MCP audit
/// records match the REST ones field for field.
fn attachment_meta_for_audit(
    account_id: u64,
    envelope_id: &str,
    content_hash: &str,
) -> AttachmentAuditMeta {
    let mut meta = AttachmentAuditMeta::default();
    if let Ok(Some(ea)) = ENVELOPE_MANAGER.get_envelope_by_id(account_id, envelope_id) {
        meta.mailbox_id = ea.envelope.mailbox_id;
        meta.parent_content_hash = Some(ea.envelope.content_hash);
        if let Some(atts) = ea.attachments {
            for att in atts {
                if att.content_hash == content_hash {
                    meta.filename = att.filename.clone();
                    meta.size = Some(att.size as u64);
                    meta.ext = att
                        .filename
                        .as_ref()
                        .and_then(|n| std::path::Path::new(n).extension())
                        .and_then(|e| e.to_str())
                        .map(|s| s.to_ascii_lowercase());
                    break;
                }
            }
        }
    }
    meta
}

// ── tools/list definitions ──────────────────────────────────────────────────

/// The 12 static tool definitions. No pagination (12 tools), no outputSchema
/// in v1, `listChanged: false` in the server capabilities.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "search_emails",
            "title": "Search emails",
            "description": "Full-text search over the mail archive with filters. Returns paginated message metadata (no bodies). Honors the caller's RBAC scope.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "text": {"type": "string", "description": "Full-text term(s)."},
                    "subject": {"type": "string"},
                    "from": {"type": "string"},
                    "to": {"type": "string"},
                    "since": {"type": "integer", "description": "Epoch milliseconds, inclusive."},
                    "before": {"type": "integer", "description": "Epoch milliseconds, exclusive."},
                    "account_ids": {"type": "array", "items": {"type": "integer"}, "description": "Scope hint; accounts the caller may not read are dropped."},
                    "mailbox_ids": {"type": "array", "items": {"type": "integer"}},
                    "has_attachment": {"type": "boolean"},
                    "tags": {"type": "array", "items": {"type": "string"}},
                    "page": {"type": "integer", "default": 1},
                    "page_size": {"type": "integer", "default": 20, "maximum": 500},
                    "sort_by": {"type": "string", "enum": ["date", "size", "internal_date", "ingest_at", "relevance"], "default": "date"}
                }
            }
        }),
        json!({
            "name": "get_email_content",
            "title": "Get email content",
            "description": "Fetch a message's full extracted content (text and/or HTML) and attachment metadata. Self-healing EML re-fetch is handled by core.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["account_id", "envelope_id"],
                "properties": {
                    "account_id": {"type": "integer"},
                    "envelope_id": {"type": "string"},
                    "include_html": {"type": "boolean", "default": false}
                }
            }
        }),
        json!({
            "name": "get_thread",
            "title": "Get thread",
            "description": "Fetch a complete conversation thread by thread id. Direct-data accounts only — not available through view accounts (use search_emails instead).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["account_id", "thread_id"],
                "properties": {
                    "account_id": {"type": "integer"},
                    "thread_id": {"type": "string"},
                    "page": {"type": "integer", "default": 1},
                    "page_size": {"type": "integer", "default": 50, "maximum": 500}
                }
            }
        }),
        json!({
            "name": "search_attachments",
            "title": "Search attachments",
            "description": "Search attachments by metadata (name, sender, subject, size, date, type). Note: filtered view accounts are excluded from attachment scope (the attachment index carries the parent sender but not recipients).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "text": {"type": "string"},
                    "subject": {"type": "string"},
                    "from": {"type": "string"},
                    "since": {"type": "integer", "description": "Epoch milliseconds, inclusive."},
                    "before": {"type": "integer", "description": "Epoch milliseconds, exclusive."},
                    "account_ids": {"type": "array", "items": {"type": "integer"}},
                    "mailbox_ids": {"type": "array", "items": {"type": "integer"}},
                    "min_size": {"type": "integer"},
                    "max_size": {"type": "integer"},
                    "attachment_name": {"type": "string"},
                    "attachment_extension": {"type": "string"},
                    "attachment_category": {"type": "string"},
                    "page": {"type": "integer", "default": 1},
                    "page_size": {"type": "integer", "default": 20, "maximum": 500}
                }
            }
        }),
        json!({
            "name": "get_attachment",
            "title": "Get attachment",
            "description": "Fetch one attachment's metadata and, when small enough, its bytes. Image attachments up to 2 MiB are returned as an inline image content block; larger or non-image attachments return metadata plus a REST download pointer.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["account_id", "envelope_id", "content_hash"],
                "properties": {
                    "account_id": {"type": "integer"},
                    "envelope_id": {"type": "string"},
                    "content_hash": {"type": "string"}
                }
            }
        }),
        json!({
            "name": "get_envelope",
            "title": "Get envelope",
            "description": "Fetch a single message envelope (headers, participants, tags, counts) by id.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["account_id", "envelope_id"],
                "properties": {
                    "account_id": {"type": "integer"},
                    "envelope_id": {"type": "string"}
                }
            }
        }),
        json!({
            "name": "list_accounts",
            "title": "List accounts",
            "description": "List archive accounts visible to the caller (id, email, name, type). No credentials or server configuration are exposed.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }
        }),
        json!({
            "name": "list_mailboxes",
            "title": "List mailboxes",
            "description": "List folders (mailboxes) of an account with message counts.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["account_id"],
                "properties": {
                    "account_id": {"type": "integer"}
                }
            }
        }),
        json!({
            "name": "get_account_stats",
            "title": "Get account stats",
            "description": "Per-account statistics: total message count and total size.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["account_id"],
                "properties": {
                    "account_id": {"type": "integer"}
                }
            }
        }),
        json!({
            "name": "run_analytics_query",
            "title": "Run analytics query",
            "description": "Run an aggregate analytics query (counts, size statistics, time histograms, top senders, per-account breakdown, attachment breakdown) over the caller's readable scope. top_recipients is a capped scan (1,000,000 documents) and reports sampled counts beyond that cap.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["metrics"],
                "properties": {
                    "query": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "since": {"type": "integer", "description": "Epoch milliseconds, inclusive."},
                            "before": {"type": "integer", "description": "Epoch milliseconds, exclusive."},
                            "account_ids": {"type": "array", "items": {"type": "integer"}},
                            "mailbox_ids": {"type": "array", "items": {"type": "integer"}},
                            "min_size": {"type": "integer"},
                            "max_size": {"type": "integer"},
                            "has_attachment": {"type": "boolean"},
                            "tags": {"type": "array", "items": {"type": "string"}}
                        }
                    },
                    "metrics": {
                        "type": "array",
                        "minItems": 1,
                        "items": {"type": "string", "enum": [
                            "message_count", "size_stats", "messages_per_period", "top_senders",
                            "per_account_breakdown", "with_without_attachment", "top_largest",
                            "distinct_senders", "size_percentiles", "attachment_breakdown",
                            "top_recipients"
                        ]}
                    },
                    "limit": {"type": "integer", "default": 10, "maximum": 1000, "description": "For top_senders/top_largest/top_recipients."},
                    "interval_ms": {"type": "integer", "default": 86400000, "minimum": 60000, "maximum": 31536000000_i64, "description": "For messages_per_period."}
                }
            }
        }),
        json!({
            "name": "list_tags",
            "title": "List tags",
            "description": "List message tags with per-tag counts across the caller's readable scope.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }
        }),
        json!({
            "name": "list_contacts",
            "title": "List contacts",
            "description": "List email addresses the caller can see in the archive (address-book suggestions). Sorted; capped at 5000.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "limit": {"type": "integer", "default": 5000, "maximum": 5000}
                }
            }
        }),
    ]
}