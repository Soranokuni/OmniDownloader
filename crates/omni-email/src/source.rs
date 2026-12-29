//! Mail source abstraction (plan P4.1).
//!
//! The watcher only talks to [`MailSource`]. Graph (plan P4.2) is the primary
//! implementation (IMAP was removed in P4.7); tests use scripted doubles.
//! Every source reduces a message to [`InboundMail`], so the parser never
//! knows where mail came from.
//!
//! A poll is two steps (plan P4.8): a cheap [`MailSource::list_changed`] of
//! headers, then [`MailSource::fetch_mail`] only for the messages the
//! database has not seen. The mailbox may be read-only, so nothing here may
//! rely on a message being marked.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::mail::InboundMail;

/// What happened to a message, as told back to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MailOutcome {
    /// Jobs (if any) are persisted: mark read, file under "processed".
    Processed,
    /// Could not be processed after retries: leave it **unread** where a
    /// human will see it (defect E-02 lost these silently).
    Failed,
}

impl MailOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Processed => "PROCESSED",
            Self::Failed => "FAILED",
        }
    }
}

/// One entry of a mailbox listing: enough to decide whether to fetch it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailHeader {
    /// Provider id, for [`MailSource::fetch_mail`].
    pub id: String,
    /// RFC 5322 `Message-ID`, with its angle brackets; may be empty.
    pub internet_message_id: String,
    pub subject: String,
    pub from_address: String,
    pub received_at: Option<DateTime<Utc>>,
    /// When the server last changed the message: arrival, a move into the
    /// inbox (a mail rescued from Junk keeps its old `received_at`), a flag.
    pub modified_at: DateTime<Utc>,
}

/// The message is no longer there (deleted or moved away between the
/// listing and the fetch). Nothing to process and nothing to retry.
#[derive(Debug, Clone)]
pub struct MailGone(pub String);

impl std::fmt::Display for MailGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "message {} is no longer in the mailbox", self.0)
    }
}

impl std::error::Error for MailGone {}

/// A fetch error that says nothing about the mail itself (P17.8): the mailbox
/// was busy, throttled or out of reach. The mail is tried again at the next
/// poll without counting an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Temporary {
    /// The server asked us to wait this long ([`crate::graph::RetryAfter`]).
    RetryAfter(std::time::Duration),
    /// A 5xx, 408 or 429 answer, a timeout, or a connection that failed.
    Other,
}

/// Whether `e`, from [`MailSource::fetch_mail`], is [`Temporary`]. Anything
/// else (a 4xx such as 400, 403 or 410, a message that cannot be read, a
/// panic turned into an error, a plain error) is `None`: a failure of the mail
/// that counts as one of its attempts. [`MailGone`] is not looked at here.
pub fn temporary_fetch_error(e: &anyhow::Error) -> Option<Temporary> {
    use std::io::ErrorKind;
    if let Some(r) = e.chain().find_map(|c| c.downcast_ref::<crate::graph::RetryAfter>()) {
        return Some(Temporary::RetryAfter(r.0));
    }
    // The outermost error of a known kind decides: a reqwest decode error is not
    // made temporary by an I/O error it may carry underneath.
    let temporary = e.chain().find_map(|c| {
        if let Some(g) = c.downcast_ref::<crate::graph::GraphError>() {
            let s = g.status.as_u16();
            return Some(g.status.is_server_error() || s == 408 || s == 429);
        }
        if let Some(r) = c.downcast_ref::<reqwest::Error>() {
            return Some(r.is_timeout() || r.is_connect() || r.is_request() || r.is_body());
        }
        if let Some(io) = c.downcast_ref::<std::io::Error>() {
            return Some(matches!(
                io.kind(),
                ErrorKind::TimedOut
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionRefused
                    | ErrorKind::NotConnected
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::Interrupted
            ));
        }
        None
    });
    (temporary == Some(true)).then_some(Temporary::Other)
}

/// Whether a failed [`MailSource::download_attachment`] is worth another try
/// later (P25.10). No: the message or the attachment is gone, the server refused
/// it (a 4xx but 408 and 429), or the file is too large for the line. Yes:
/// everything else, bounded by the retry limit.
///
/// Not [`temporary_fetch_error`]: reqwest reports a connection dropped in the
/// middle of a body as a decode error, which that one calls permanent.
pub fn attachment_failure_passes(e: &anyhow::Error) -> bool {
    use crate::graph::{AttachmentTooSlow, GraphError, RetryAfter};
    if e.chain().any(|c| c.is::<RetryAfter>()) {
        return true;
    }
    e.chain()
        .find_map(|c| {
            if c.is::<MailGone>() {
                return Some(false);
            }
            if let Some(slow) = c.downcast_ref::<AttachmentTooSlow>() {
                return Some(slow.again);
            }
            let status = c.downcast_ref::<GraphError>()?.status;
            Some(status.is_server_error() || matches!(status.as_u16(), 408 | 429))
        })
        .unwrap_or(true)
}

/// Mailbox reachability, for the admin Mail card.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MailHealth {
    pub ok: bool,
    /// One operator-readable line. Never carries a credential.
    pub detail: String,
}

#[async_trait]
pub trait MailSource: Send + Sync {
    /// Short description for logs and the status bar, e.g. `graph ingest@example.gr`.
    fn describe(&self) -> String;

    /// Stable name of the mailbox, for its checkpoint row, e.g.
    /// `graph:ingest@example.gr`. Must not change between runs.
    fn checkpoint_key(&self) -> String;

    /// Credentials and addresses are present. An unconfigured source is
    /// reported as disabled, not as an outage.
    fn is_configured(&self) -> bool;

    /// Inbox messages changed at or after `since`, oldest change first, at
    /// most `max`. Read-only: listing marks nothing.
    async fn list_changed(&self, since: DateTime<Utc>, max: usize) -> Result<Vec<MailHeader>>;

    /// [`Self::list_changed`], and only mail received at or after
    /// `received_since` (P18.16: never mail from before today 00:00). A source
    /// that cannot filter by received time lists as `list_changed` does; the
    /// watcher checks each mail's received time again either way.
    async fn list_changed_received_since(
        &self,
        since: DateTime<Utc>,
        _received_since: DateTime<Utc>,
        max: usize,
    ) -> Result<Vec<MailHeader>> {
        self.list_changed(since, max).await
    }

    /// The full message, attachment metadata included. A message that has
    /// vanished since the listing is a [`MailGone`] error.
    async fn fetch_mail(&self, id: &str) -> Result<InboundMail>;

    /// Record the outcome on the server. Called only after everything the
    /// message produced has been persisted. A read-only source does nothing:
    /// the database, not the mailbox, is what records a message as handled.
    async fn mark_processed(&self, mail_id: &str, outcome: MailOutcome) -> Result<()>;

    /// Save one attachment to `dest` (a file path) and return it.
    async fn download_attachment(&self, mail_id: &str, attachment_id: &str, dest: &Path) -> Result<PathBuf>;

    /// Whether a later poll of this source can try a failed attachment again (P25.10).
    fn tries_attachments_again(&self) -> bool {
        true
    }

    /// Reply to the sender from the ingest mailbox (plan P5.2).
    async fn reply(&self, mail_id: &str, html: &str, text: &str) -> Result<()>;

    async fn health(&self) -> MailHealth;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{GraphError, RetryAfter};
    use std::io::ErrorKind;
    use std::time::Duration;

    fn graph(status: u16) -> anyhow::Error {
        anyhow::Error::new(GraphError {
            status: reqwest::StatusCode::from_u16(status).unwrap(),
            message: "Example message".into(),
        })
    }

    fn io(kind: ErrorKind) -> anyhow::Error {
        anyhow::Error::new(std::io::Error::from(kind)).context("reading from the mail server")
    }

    /// A client that never uses a proxy: these requests stay on loopback.
    fn client(timeout: Duration) -> reqwest::Client {
        reqwest::Client::builder().no_proxy().timeout(timeout).build().unwrap()
    }

    #[test]
    fn a_retry_after_and_a_busy_or_throttled_answer_are_temporary() {
        let wait = anyhow::Error::new(RetryAfter(Duration::from_secs(30))).context("fetching a message");
        assert_eq!(temporary_fetch_error(&wait), Some(Temporary::RetryAfter(Duration::from_secs(30))));
        for status in [500, 502, 503, 504, 408, 429] {
            assert_eq!(temporary_fetch_error(&graph(status)), Some(Temporary::Other), "{status}");
            let wrapped = graph(status).context("attachments unreadable");
            assert_eq!(temporary_fetch_error(&wrapped), Some(Temporary::Other), "{status} under a context");
        }
    }

    #[test]
    fn a_refused_request_or_an_unreadable_mail_is_not_temporary() {
        for status in [400, 401, 403, 404, 410, 413] {
            assert_eq!(temporary_fetch_error(&graph(status)), None, "{status}");
        }
        assert_eq!(temporary_fetch_error(&anyhow::anyhow!("no subject line in the message")), None);
        let panic = anyhow::anyhow!("internal error while reading this mail: byte index 7 is not a char boundary");
        assert_eq!(temporary_fetch_error(&panic), None, "a panic is a failure of the mail");
        let gone = anyhow::Error::new(MailGone("id1".into()));
        assert_eq!(temporary_fetch_error(&gone), None);
    }

    /// P25.10: which failed attachment downloads are tried again.
    #[test]
    fn a_failed_attachment_passes_unless_it_is_gone_refused_or_too_large_for_the_line() {
        use crate::graph::AttachmentTooSlow;
        let passes = |e: anyhow::Error| attachment_failure_passes(&e.context("saving the attachment"));
        assert!(passes(anyhow::Error::new(RetryAfter(Duration::from_secs(30)))));
        for status in [500, 502, 503, 504, 408, 429] {
            assert!(passes(graph(status)), "{status}");
        }
        for status in [400, 401, 403, 404, 410] {
            assert!(!passes(graph(status)), "{status}");
        }
        assert!(!passes(anyhow::Error::new(MailGone("id1".into()))));
        assert!(passes(anyhow::Error::new(AttachmentTooSlow { secs: 70, again: true })));
        assert!(!passes(anyhow::Error::new(AttachmentTooSlow { secs: 900, again: false })));
        // A locked or full disk, a stall, a sign-in: bounded by the retry limit.
        assert!(passes(io(ErrorKind::PermissionDenied)));
        assert!(passes(anyhow::anyhow!("the attachment stopped arriving: nothing for 60 s")));
        assert!(passes(anyhow::anyhow!("Graph login failed (401 Unauthorized): x")));
    }

    #[test]
    fn a_dropped_or_timed_out_connection_is_temporary_and_a_refused_file_is_not() {
        for kind in [
            ErrorKind::TimedOut,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionRefused,
            ErrorKind::NotConnected,
            ErrorKind::BrokenPipe,
            ErrorKind::UnexpectedEof,
            ErrorKind::Interrupted,
        ] {
            assert_eq!(temporary_fetch_error(&io(kind)), Some(Temporary::Other), "{kind:?}");
        }
        for kind in [ErrorKind::PermissionDenied, ErrorKind::NotFound, ErrorKind::InvalidData, ErrorKind::Other] {
            assert_eq!(temporary_fetch_error(&io(kind)), None, "{kind:?}");
        }
    }

    #[tokio::test]
    async fn a_connection_refused_by_the_server_is_temporary() {
        // Port 1 on loopback: nothing listens there.
        let e = client(Duration::from_secs(10)).get("http://127.0.0.1:1/").send().await.unwrap_err();
        assert!(e.is_connect(), "{e:?}");
        let e = anyhow::Error::new(e).context("cannot reach Graph");
        assert_eq!(temporary_fetch_error(&e), Some(Temporary::Other));
    }

    #[tokio::test]
    async fn a_server_that_never_answers_times_out_as_temporary() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Accepts the connection and says nothing until the client gives up.
        let silent = tokio::spawn(async move {
            let (_conn, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let e = client(Duration::from_millis(200)).get(format!("http://{addr}/")).send().await.unwrap_err();
        silent.abort();
        assert!(e.is_timeout(), "{e:?}");
        let e = anyhow::Error::new(e).context("cannot reach Graph");
        assert_eq!(temporary_fetch_error(&e), Some(Temporary::Other));
    }

    #[tokio::test]
    async fn an_answer_that_is_not_json_is_not_temporary() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = conn.read(&mut buf).await;
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc")
                .await
                .unwrap();
        });
        let resp = client(Duration::from_secs(10)).get(format!("http://{addr}/")).send().await.unwrap();
        let e = resp.json::<serde_json::Value>().await.unwrap_err();
        server.await.unwrap();
        assert!(e.is_decode(), "{e:?}");
        let e = anyhow::Error::new(e).context("unreadable Graph response");
        assert_eq!(temporary_fetch_error(&e), None);
        // A request that could not even be built is not the mailbox's fault either.
        let e = client(Duration::from_secs(10)).get("http://exa mple.invalid:99999/").send().await.unwrap_err();
        assert!(e.is_builder(), "{e:?}");
        assert_eq!(temporary_fetch_error(&anyhow::Error::new(e).context("cannot reach Graph")), None);
    }
}
