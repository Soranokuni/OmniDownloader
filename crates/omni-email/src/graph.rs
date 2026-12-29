//! Microsoft Graph [`MailSource`] (plan P4.2, defect E-01).
//!
//! OAuth2 client credentials against the station tenant, then plain REST.
//! Fully async on reqwest — no blocking client, no `spawn_blocking` (E-05).
//!
//! The station's app holds `Mail.Read` only (plan P4.8), so by default the
//! mailbox is never written: nothing is marked read or moved, and the
//! database alone records what was handled. With `graph.write_access` (and
//! `Mail.ReadWrite`) the mailbox also shows it:
//! * processed mail is marked read and moved to `Omni/Processed`;
//! * mail that could not be processed is moved to `Omni/Failed` and left
//!   **unread**, so a human sees it (E-02);
//! * folders are created on first use.

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::{Method, RequestBuilder, Response, StatusCode, Url};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tracing::{info, warn};

use omni_core::config::GraphConfig;

use crate::mail::{AttachmentMeta, InboundMail};
use crate::source::{MailGone, MailHeader, MailHealth, MailOutcome, MailSource};

/// Headers per listing page. Graph allows up to 1000 for messages; a small
/// page keeps each response quick, and `$select` keeps each entry tiny.
const LIST_PAGE: usize = 100;

/// What a full fetch selects. The listing selects [`HEADER_FIELDS`] only.
const MESSAGE_FIELDS: &str =
    "id,internetMessageId,subject,from,toRecipients,ccRecipients,receivedDateTime,lastModifiedDateTime,body,hasAttachments,internetMessageHeaders";
const HEADER_FIELDS: &str = "id,internetMessageId,subject,from,receivedDateTime,lastModifiedDateTime";

/// Graph's default message id changes when a mail is moved; the stored id must
/// survive `write_access`'s moves (P17.27).
const IMMUTABLE_IDS: &str = "IdType=\"ImmutableId\"";

pub const LOGIN_BASE: &str = "https://login.microsoftonline.com";
pub const GRAPH_BASE: &str = "https://graph.microsoft.com";

/// Refresh this long before the token says it expires.
const TOKEN_MARGIN: Duration = Duration::from_secs(120);

/// The server asked us to wait (HTTP 429, or 503 with `Retry-After`).
///
/// Carried in the anyhow chain so the poll loop can honour it instead of
/// hammering a throttled tenant.
#[derive(Debug, Clone, Copy)]
pub struct RetryAfter(pub Duration);

impl std::fmt::Display for RetryAfter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Graph asked to retry after {}s", self.0.as_secs())
    }
}

impl std::error::Error for RetryAfter {}

/// Graph answered with an error status. `message` is Graph's own
/// `error.message`, which names the problem and carries no credential.
#[derive(Debug, Clone)]
pub struct GraphError {
    pub status: StatusCode,
    pub message: String,
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Graph returned {}: {}", self.status, self.message)
    }
}

impl std::error::Error for GraphError {}

/// An attachment that kept arriving but not within its size's time (P17.22).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentTooSlow {
    pub secs: u64,
    /// Worth another try (P25.10): the time allowed was short. A large file on a
    /// line too slow for it would hold up new mail for up to 35 min a try.
    pub again: bool,
}

/// The longest time allowed to an attachment that is tried again when it did not arrive in it.
const TOO_SLOW_AGAIN_MAX: Duration = Duration::from_secs(300);

impl AttachmentTooSlow {
    pub fn after(limit: Duration) -> Self {
        Self { secs: limit.as_secs(), again: limit <= TOO_SLOW_AGAIN_MAX }
    }
}

impl std::fmt::Display for AttachmentTooSlow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the attachment did not arrive within {} s (60 s plus its size at 1 MB/s)", self.secs)
    }
}

impl std::error::Error for AttachmentTooSlow {}

fn graph_status(e: &anyhow::Error) -> Option<StatusCode> {
    e.chain().find_map(|c| c.downcast_ref::<GraphError>()).map(|g| g.status)
}

struct Token {
    value: String,
    valid_until: Instant,
}

pub struct GraphMailSource {
    http: reqwest::Client,
    cfg: GraphConfig,
    login_base: String,
    graph_base: String,
    token: Mutex<Option<Token>>,
    /// Folder path ("Omni/Processed") → Graph folder id, resolved once.
    folders: Mutex<HashMap<String, String>>,
    attachment_timing: AttachmentTiming,
    /// Graph refused the listing with the received-time clause (HTTP 400,
    /// P18.16): list by change time only for the life of this source. The
    /// watcher checks each mail's received time itself.
    received_filter_refused: AtomicBool,
}

/// How long an attachment download may take (P17.22): a base time plus its
/// size at a slow but sane rate, and an idle limit for a transfer that stops.
#[derive(Clone, Copy, Debug)]
pub struct AttachmentTiming {
    pub base: Duration,
    pub bytes_per_sec: u64,
    pub idle: Duration,
}

impl Default for AttachmentTiming {
    fn default() -> Self {
        Self { base: Duration::from_secs(60), bytes_per_sec: 1_048_576, idle: Duration::from_secs(60) }
    }
}

/// The largest attachment the parser takes by default
/// (`parser.max_attachment_mb`); the size assumed when the length is unknown.
pub const ATTACHMENT_MAX_BYTES: u64 = 2048 * 1024 * 1024;

/// The whole time an attachment of `len` bytes may take.
pub fn attachment_deadline(len: Option<u64>, t: &AttachmentTiming) -> Duration {
    let bytes = len.unwrap_or(ATTACHMENT_MAX_BYTES);
    let rate = t.bytes_per_sec.max(1);
    t.base.saturating_add(Duration::from_secs(bytes.div_ceil(rate)))
}

impl std::fmt::Debug for GraphMailSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // No secret, no token: this can end up in a log line.
        f.debug_struct("GraphMailSource")
            .field("tenant_id", &self.cfg.tenant_id)
            .field("client_id", &self.cfg.client_id)
            .field("mailbox", &self.cfg.mailbox)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
}

fn default_expires_in() -> u64 {
    3600
}

#[derive(Deserialize)]
struct GList<T> {
    value: Vec<T>,
    #[serde(default, rename = "@odata.nextLink")]
    next_link: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct GAddress {
    #[serde(default)]
    name: String,
    #[serde(default)]
    address: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct GRecipient {
    #[serde(default)]
    email_address: GAddress,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct GBody {
    #[serde(default)]
    content_type: String,
    #[serde(default)]
    content: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GMessage {
    id: String,
    #[serde(default)]
    internet_message_id: Option<String>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    from: Option<GRecipient>,
    #[serde(default)]
    to_recipients: Vec<GRecipient>,
    #[serde(default)]
    cc_recipients: Vec<GRecipient>,
    #[serde(default)]
    received_date_time: Option<DateTime<Utc>>,
    #[serde(default)]
    last_modified_date_time: Option<DateTime<Utc>>,
    #[serde(default)]
    body: Option<GBody>,
    #[serde(default)]
    has_attachments: bool,
    /// The message's internet headers (P18.13: `List-Unsubscribe`). Absent
    /// when Graph does not return them: the mail then counts as not bulk.
    #[serde(default, rename = "internetMessageHeaders")]
    headers: Option<Vec<GHeader>>,
}

#[derive(Deserialize, Default)]
struct GHeader {
    #[serde(default)]
    name: String,
    #[serde(default)]
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GAttachment {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    is_inline: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GFolder {
    id: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    unread_item_count: Option<i64>,
}

impl GraphMailSource {
    pub fn new(cfg: GraphConfig) -> Self {
        Self::with_endpoints(cfg, LOGIN_BASE, GRAPH_BASE)
    }

    /// Point at other endpoints: a national cloud, or a mock server in tests.
    pub fn with_endpoints(cfg: GraphConfig, login_base: &str, graph_base: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();
        Self {
            http,
            cfg,
            login_base: login_base.trim_end_matches('/').to_string(),
            graph_base: graph_base.trim_end_matches('/').to_string(),
            token: Mutex::new(None),
            folders: Mutex::new(HashMap::new()),
            attachment_timing: AttachmentTiming::default(),
            received_filter_refused: AtomicBool::new(false),
        }
    }

    /// Other attachment time limits (tests).
    pub fn with_attachment_timing(mut self, t: AttachmentTiming) -> Self {
        self.attachment_timing = t;
        self
    }

    /// `{graph}/v1.0/users/{mailbox}/{segments...}`, each segment escaped.
    fn url(&self, segments: &[&str]) -> Result<Url> {
        let mut url = Url::parse(&self.graph_base).context("bad Graph base URL")?;
        {
            let mut p = url.path_segments_mut().map_err(|_| anyhow!("bad Graph base URL"))?;
            p.pop_if_empty().push("v1.0").push("users").push(self.cfg.mailbox.trim());
            for s in segments {
                p.push(s);
            }
        }
        Ok(url)
    }

    async fn token(&self, force_refresh: bool) -> Result<String> {
        let mut guard = self.token.lock().await;
        if !force_refresh {
            if let Some(t) = guard.as_ref() {
                if Instant::now() < t.valid_until {
                    return Ok(t.value.clone());
                }
            }
        }
        let url = format!(
            "{}/{}/oauth2/v2.0/token",
            self.login_base,
            urlencode(self.cfg.tenant_id.trim())
        );
        let resp = self
            .http
            .post(&url)
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", self.cfg.client_id.trim()),
                ("client_secret", self.cfg.client_secret.as_str()),
                ("scope", "https://graph.microsoft.com/.default"),
            ])
            .send()
            .await
            // The URL names the tenant: never in the log (P17.27).
            .map_err(reqwest::Error::without_url)
            .context("cannot reach login.microsoftonline.com")?;
        let status = resp.status();
        if !status.is_success() {
            // The body is an AAD error ("AADSTS7000215: Invalid client secret
            // provided"); it names the problem and carries no secret.
            let body = resp.text().await.unwrap_or_default();
            let code = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("error_description").and_then(|d| d.as_str()).map(String::from))
                .unwrap_or(body);
            let first_line = code.lines().next().unwrap_or("").chars().take(200).collect::<String>();
            bail!("Graph login failed ({status}): {first_line}");
        }
        let t: TokenResponse = resp.json().await.map_err(reqwest::Error::without_url).context("unreadable token response")?;
        let life = Duration::from_secs(t.expires_in).saturating_sub(TOKEN_MARGIN);
        *guard = Some(Token {
            value: t.access_token.clone(),
            valid_until: Instant::now() + life,
        });
        Ok(t.access_token)
    }

    /// Send with a bearer token; on 401 refresh the token once and retry.
    /// 429 and 503-with-Retry-After become a [`RetryAfter`] error.
    async fn send(&self, build: impl Fn(&reqwest::Client) -> RequestBuilder) -> Result<Response> {
        let mut refreshed = false;
        loop {
            let token = self.token(refreshed).await?;
            // Every Graph URL names the mailbox: the error keeps its type (P17.8
            // reads it) but not its URL (P17.27).
            let resp = build(&self.http)
                .bearer_auth(&token)
                .header("Prefer", IMMUTABLE_IDS)
                .send()
                .await
                .map_err(reqwest::Error::without_url)
                .context("cannot reach Graph")?;
            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED && !refreshed {
                refreshed = true;
                continue;
            }
            if status == StatusCode::TOO_MANY_REQUESTS
                || (status == StatusCode::SERVICE_UNAVAILABLE && resp.headers().contains_key("retry-after"))
            {
                let secs = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(30);
                return Err(anyhow::Error::new(RetryAfter(Duration::from_secs(secs.clamp(1, 600)))));
            }
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                let msg = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v.pointer("/error/message").and_then(|m| m.as_str()).map(String::from))
                    .unwrap_or(body);
                return Err(anyhow::Error::new(GraphError {
                    status,
                    message: msg.chars().take(200).collect(),
                }));
            }
            return Ok(resp);
        }
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: Url) -> Result<T> {
        let resp = self.send(|c| c.get(url.clone())).await?;
        resp.json().await.map_err(reqwest::Error::without_url).context("unreadable Graph response")
    }

    async fn send_json(&self, method: Method, url: Url, body: serde_json::Value) -> Result<Response> {
        self.send(|c| c.request(method.clone(), url.clone()).json(&body)).await
    }

    /// Folder id for a path like `Omni/Processed`, creating what is missing.
    async fn folder_id(&self, path: &str) -> Result<String> {
        if let Some(id) = self.folders.lock().await.get(path) {
            return Ok(id.clone());
        }
        let mut parent: Option<String> = None;
        for name in path.split('/').map(str::trim).filter(|s| !s.is_empty()) {
            let list_url = match &parent {
                None => self.url(&["mailFolders"])?,
                Some(p) => self.url(&["mailFolders", p, "childFolders"])?,
            };
            let mut filtered = list_url.clone();
            filtered
                .query_pairs_mut()
                .append_pair("$filter", &format!("displayName eq '{}'", name.replace('\'', "''")))
                .append_pair("$select", "id,displayName");
            let found: GList<GFolder> = self.get_json(filtered).await?;
            let id = match found.value.into_iter().find(|f| f.display_name.eq_ignore_ascii_case(name)) {
                Some(f) => f.id,
                None => {
                    info!("Graph: creating mail folder '{name}' in {}", self.cfg.mailbox);
                    let created: GFolder = self
                        .send_json(Method::POST, list_url, serde_json::json!({ "displayName": name }))
                        .await?
                        .json()
                        .await
                        .map_err(reqwest::Error::without_url)
                        .context("unreadable folder-creation response")?;
                    created.id
                }
            };
            parent = Some(id);
        }
        let id = parent.ok_or_else(|| anyhow!("empty folder path"))?;
        self.folders.lock().await.insert(path.to_string(), id.clone());
        Ok(id)
    }

    async fn attachments(&self, message_id: &str) -> Result<Vec<AttachmentMeta>> {
        let mut url = self.url(&["messages", message_id, "attachments"])?;
        url.query_pairs_mut().append_pair("$select", "id,name,contentType,size,isInline");
        let list: GList<GAttachment> = self.get_json(url).await?;
        Ok(list
            .value
            .into_iter()
            // Inline parts are signature logos and pasted screenshots.
            .filter(|a| !a.is_inline)
            .map(|a| AttachmentMeta {
                id: a.id,
                name: a.name,
                content_type: a.content_type.unwrap_or_default().to_ascii_lowercase(),
                size: a.size,
            })
            .collect())
    }

    fn to_inbound(&self, m: GMessage, attachments: Vec<AttachmentMeta>) -> InboundMail {
        let from = m.from.unwrap_or_default().email_address;
        let body = m.body.unwrap_or_default();
        let (body_text, body_html) = if body.content_type.eq_ignore_ascii_case("html") {
            (String::new(), Some(body.content))
        } else {
            (body.content, None)
        };
        let list_unsubscribe = m
            .headers
            .iter()
            .flatten()
            .any(|h| h.name.trim().eq_ignore_ascii_case("List-Unsubscribe") && !h.value.trim().is_empty());
        let auto_generated =
            crate::mail::auto_generated(m.headers.iter().flatten().map(|h| (h.name.as_str(), h.value.as_str())));
        InboundMail {
            auto_generated,
            list_unsubscribe,
            id: m.id,
            internet_message_id: m.internet_message_id.unwrap_or_default(),
            from_address: from.address.trim().to_lowercase(),
            from_name: from.name,
            to: m.to_recipients.into_iter().map(|r| r.email_address.address.to_lowercase()).collect(),
            cc: m.cc_recipients.into_iter().map(|r| r.email_address.address.to_lowercase()).collect(),
            subject: m.subject.unwrap_or_default(),
            received_at: m.received_date_time,
            body_text,
            body_html,
            attachments,
            ..Default::default()
        }
    }
}

impl GraphMailSource {
    /// A `@odata.nextLink` is followed only on the Graph host we were given:
    /// the bearer token goes with it.
    fn same_origin(&self, link: &str) -> Result<Url> {
        let url = Url::parse(link).context("unreadable @odata.nextLink")?;
        let base = Url::parse(&self.graph_base).context("bad Graph base URL")?;
        if url.origin() != base.origin() {
            bail!("Graph paging link points at another host ({}); not followed", url.origin().ascii_serialization());
        }
        Ok(url)
    }

    /// The admin panel's "Test mailbox" (plan P4.7): sign in, then read the
    /// inbox folder and one message id. Reading the folder alone would not
    /// prove the app may read messages. Each failure says what to fix.
    pub async fn test_access(&self) -> Result<String> {
        if !self.is_configured() {
            bail!("Fill in tenant id, client id, mailbox and the client secret first.");
        }
        self.token(true).await?;
        let explain = |e: anyhow::Error| match graph_status(&e) {
            Some(StatusCode::FORBIDDEN) | Some(StatusCode::UNAUTHORIZED) => anyhow!(
                "Signed in, but the app may not read {}: grant Mail.Read (application) with admin                  consent, and check the application access policy covers this mailbox.",
                self.cfg.mailbox
            ),
            Some(StatusCode::NOT_FOUND) => anyhow!("Signed in, but there is no mailbox {} in this tenant.", self.cfg.mailbox),
            _ => e,
        };
        let mut inbox_url = self.url(&["mailFolders", "Inbox"])?;
        inbox_url.query_pairs_mut().append_pair("$select", "id,displayName,unreadItemCount");
        let inbox: GFolder = self.get_json(inbox_url).await.map_err(explain)?;
        let mut one = self.url(&["mailFolders", "Inbox", "messages"])?;
        one.query_pairs_mut().append_pair("$top", "1").append_pair("$select", "id");
        let _: GList<serde_json::Value> = self.get_json(one).await.map_err(explain)?;
        Ok(format!(
            "Signed in; the Inbox of {} is readable ({} unread).",
            self.cfg.mailbox,
            inbox.unread_item_count.unwrap_or(0)
        ))
    }
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The `$filter` of a listing: changed at or after `since` and, when given,
/// received at or after `received_since` (P18.16: never mail from before
/// today 00:00). Not `isRead`: with Mail.Read nothing can be marked read, and
/// a person opening the mailbox in Outlook would hide mail from us. Graph
/// wants the `$orderby` property (lastModifiedDateTime) first in `$filter`.
pub fn list_filter(since: DateTime<Utc>, received_since: Option<DateTime<Utc>>) -> String {
    let at = |t: DateTime<Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    match received_since {
        Some(r) => format!("lastModifiedDateTime ge {} and receivedDateTime ge {}", at(since), at(r)),
        None => format!("lastModifiedDateTime ge {}", at(since)),
    }
}

impl GraphMailSource {
    /// Inbox messages changed since `since` (and received since `received_since`), oldest change first.
    async fn list(&self, since: DateTime<Utc>, received_since: Option<DateTime<Utc>>, max: usize) -> Result<Vec<MailHeader>> {
        let mut url = self.url(&["mailFolders", "Inbox", "messages"])?;
        url.query_pairs_mut()
            .append_pair("$filter", &list_filter(since, received_since))
            .append_pair("$orderby", "lastModifiedDateTime asc")
            .append_pair("$top", &LIST_PAGE.min(max.max(1)).to_string())
            .append_pair("$select", HEADER_FIELDS);
        let mut out = Vec::new();
        let mut next = Some(url);
        while let Some(page_url) = next.take() {
            let page: GList<GMessage> = self.get_json(page_url).await?;
            for m in page.value {
                // Graph always sends it; a message without one cannot be
                // placed against the checkpoint, so it is not listed.
                let Some(modified_at) = m.last_modified_date_time else {
                    warn!("Graph: message {} has no lastModifiedDateTime; skipped", m.id);
                    continue;
                };
                out.push(MailHeader {
                    internet_message_id: m.internet_message_id.unwrap_or_default(),
                    subject: m.subject.unwrap_or_default(),
                    from_address: m.from.unwrap_or_default().email_address.address.trim().to_lowercase(),
                    received_at: m.received_date_time,
                    modified_at,
                    id: m.id,
                });
            }
            if out.len() >= max {
                out.truncate(max);
                break;
            }
            next = match page.next_link {
                Some(link) => Some(self.same_origin(&link)?),
                None => None,
            };
        }
        Ok(out)
    }
}

#[async_trait]
impl MailSource for GraphMailSource {
    fn describe(&self) -> String {
        format!("graph {}", self.cfg.mailbox)
    }

    fn is_configured(&self) -> bool {
        self.cfg.is_configured()
    }

    fn checkpoint_key(&self) -> String {
        format!("graph:{}", self.cfg.mailbox.trim().to_lowercase())
    }

    async fn list_changed(&self, since: DateTime<Utc>, max: usize) -> Result<Vec<MailHeader>> {
        self.list(since, None, max).await
    }

    async fn list_changed_received_since(
        &self,
        since: DateTime<Utc>,
        received_since: DateTime<Utc>,
        max: usize,
    ) -> Result<Vec<MailHeader>> {
        // Nobody has seen Exchange Online answer this filter live: a 400
        // (InefficientFilter or the like) turns it off for this source, once.
        if !self.received_filter_refused.load(Ordering::SeqCst) {
            match self.list(since, Some(received_since), max).await {
                Err(e) if graph_status(&e) == Some(StatusCode::BAD_REQUEST) => {
                    if !self.received_filter_refused.swap(true, Ordering::SeqCst) {
                        warn!("Graph refused the received-time filter ({e}); listing by change time only from now on. Each mail's received time is still checked.");
                    }
                }
                other => return other,
            }
        }
        self.list(since, None, max).await
    }

    async fn fetch_mail(&self, id: &str) -> Result<InboundMail> {
        let mut url = self.url(&["messages", id])?;
        url.query_pairs_mut().append_pair("$select", MESSAGE_FIELDS);
        // The HTML as sent, not Graph's text rendering: our own converter
        // keeps the address behind a hyperlinked word and is what the
        // golden fixtures test (plan P4.10).
        let m: GMessage = match self.get_json(url).await {
            Ok(m) => m,
            Err(e) if graph_status(&e) == Some(StatusCode::NOT_FOUND) => {
                return Err(anyhow::Error::new(MailGone(id.to_string())));
            }
            Err(e) => return Err(e),
        };
        let attachments = if m.has_attachments {
            // An error here fails the fetch: better to retry the message next
            // poll than to parse it without the video it carries.
            self.attachments(&m.id).await.context("attachments unreadable")?
        } else {
            Vec::new()
        };
        Ok(self.to_inbound(m, attachments))
    }

    async fn mark_processed(&self, mail_id: &str, outcome: MailOutcome) -> Result<()> {
        if !self.cfg.write_access {
            // Mail.Read only: the database is the record (plan P4.8).
            return Ok(());
        }
        let folder = match outcome {
            MailOutcome::Processed => {
                // Read first: if the move fails, a read message is already
                // out of the unread filter and is not fetched again.
                self.send_json(
                    Method::PATCH,
                    self.url(&["messages", mail_id])?,
                    serde_json::json!({ "isRead": true }),
                )
                .await?;
                self.cfg.processed_folder.clone()
            }
            // Left unread: that is what makes a human look at it.
            MailOutcome::Failed => self.cfg.failed_folder.clone(),
        };
        let dest = self.folder_id(&folder).await?;
        self.send_json(
            Method::POST,
            self.url(&["messages", mail_id, "move"])?,
            serde_json::json!({ "destinationId": dest }),
        )
        .await?;
        Ok(())
    }

    async fn download_attachment(&self, mail_id: &str, attachment_id: &str, dest: &Path) -> Result<PathBuf> {
        let url = self.url(&["messages", mail_id, "attachments", attachment_id, "$value"])?;
        let t = self.attachment_timing;
        let started = tokio::time::Instant::now();
        // The client's 60 s total is lifted for this request only: the
        // deadline below, from the attachment's size, is the real limit.
        // The answer itself must start within the base limit: the long total
        // is for the body only (P17.22).
        let mut resp = tokio::time::timeout(
            t.base,
            self.send(|c| c.get(url.clone()).timeout(attachment_deadline(None, &t) + t.idle)),
        )
        .await
        .map_err(|_| anyhow!("Graph did not start sending the attachment within {} s", t.base.as_secs()))??;
        let limit = attachment_deadline(resp.content_length(), &t);
        let deadline = started + limit;
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        // Streamed: a 2 GB rush file must not be held in memory.
        let partial = dest.with_extension("part");
        let mut file = tokio::fs::File::create(&partial).await?;
        let written: Result<()> = async {
            loop {
                let wait_until = deadline.min(tokio::time::Instant::now() + t.idle);
                let chunk = match tokio::time::timeout_at(wait_until, resp.chunk()).await {
                    Ok(r) => r.map_err(reqwest::Error::without_url).context("attachment download interrupted")?,
                    Err(_) if tokio::time::Instant::now() >= deadline => {
                        return Err(anyhow::Error::new(AttachmentTooSlow::after(limit)))
                    }
                    Err(_) => return Err(anyhow!("the attachment stopped arriving: nothing for {} s", t.idle.as_secs())),
                };
                match chunk {
                    Some(chunk) => file.write_all(&chunk).await?,
                    None => break,
                }
            }
            file.flush().await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&partial, dest).await?;
            Ok(())
        }
        .await;
        if let Err(e) = written {
            // No half-written file is left behind (P17.22).
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(e);
        }
        Ok(dest.to_path_buf())
    }

    async fn reply(&self, mail_id: &str, html: &str, _text: &str) -> Result<()> {
        self.send_json(
            Method::POST,
            self.url(&["messages", mail_id, "reply"])?,
            serde_json::json!({ "message": { "body": { "contentType": "HTML", "content": html } } }),
        )
        .await?;
        Ok(())
    }

    async fn health(&self) -> MailHealth {
        if !self.is_configured() {
            return MailHealth {
                ok: false,
                detail: "Graph not configured".into(),
            };
        }
        let probe = async {
            let mut url = self.url(&["mailFolders", "Inbox"])?;
            url.query_pairs_mut().append_pair("$select", "id,displayName,unreadItemCount");
            let inbox: GFolder = self.get_json(url).await?;
            Ok::<_, anyhow::Error>(inbox.unread_item_count.unwrap_or(0))
        };
        match probe.await {
            Ok(unread) => MailHealth {
                ok: true,
                detail: format!("{}: {unread} unread", self.cfg.mailbox),
            },
            Err(e) => MailHealth {
                ok: false,
                detail: e.to_string().chars().take(200).collect(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P25.10: five minutes is the longest time that is given twice.
    #[test]
    fn an_attachment_too_slow_for_a_long_time_is_not_tried_again() {
        assert!(AttachmentTooSlow::after(Duration::from_secs(300)).again);
        assert!(!AttachmentTooSlow::after(Duration::from_millis(300_001)).again);
        let t = AttachmentTiming::default();
        assert!(!AttachmentTooSlow::after(attachment_deadline(Some(241 * 1024 * 1024), &t)).again, "60 + 241 s");
    }

    #[test]
    fn an_attachment_gets_a_minute_plus_its_size_at_1_mb_per_second() {
        let t = AttachmentTiming::default();
        assert_eq!(attachment_deadline(Some(150 * 1024 * 1024), &t), Duration::from_secs(210));
        assert_eq!(attachment_deadline(Some(0), &t), Duration::from_secs(60));
        assert_eq!(attachment_deadline(None, &t), Duration::from_secs(60 + 2048));
    }

    /// P18.13: `List-Unsubscribe` among Graph's `internetMessageHeaders`
    /// (any letter case) makes the mail bulk; without the field it is not.
    #[test]
    fn list_unsubscribe_is_read_from_the_message_headers() {
        let src = GraphMailSource::new(GraphConfig::default());
        let message = |headers: Option<serde_json::Value>| {
            let mut v = serde_json::json!({
                "id": "AAMk-1",
                "subject": "Weekly",
                "from": { "emailAddress": { "name": "News", "address": "news@letter.example" } },
                "body": { "contentType": "text", "content": "Hello" },
            });
            if let Some(h) = headers {
                v["internetMessageHeaders"] = h;
            }
            serde_json::from_value::<GMessage>(v).unwrap()
        };
        let bulk = message(Some(serde_json::json!([
            { "name": "Received", "value": "from mx.letter.example" },
            { "name": "list-unsubscribe", "value": "<https://letter.example/u?x=1>" },
        ])));
        assert!(src.to_inbound(bulk, Vec::new()).list_unsubscribe);
        let other = message(Some(serde_json::json!([{ "name": "Received", "value": "from mx.letter.example" }])));
        assert!(!src.to_inbound(other, Vec::new()).list_unsubscribe);
        assert!(!src.to_inbound(message(None), Vec::new()).list_unsubscribe);
        // P22.1: the headers of automatic mail, by the same rule as a saved file's.
        let header = |name: &str, value: &str| message(Some(serde_json::json!([{ "name": name, "value": value }])));
        assert!(src.to_inbound(header("list-id", "<weekly.letter.example>"), Vec::new()).auto_generated);
        assert!(src.to_inbound(header("Auto-Submitted", "auto-generated"), Vec::new()).auto_generated);
        assert!(!src.to_inbound(header("Auto-Submitted", "no"), Vec::new()).auto_generated);
        assert!(!src.to_inbound(message(None), Vec::new()).auto_generated);
    }
}
