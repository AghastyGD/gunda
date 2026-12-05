//! The capture wire protocol.
//!
//! Messages are JSON objects with a `kind` field. The extension is free to send
//! fields this build does not know: unknown fields are ignored on purpose, so a
//! newer extension keeps working with an older Gunda. An unknown `kind`, on the
//! other hand, is refused rather than guessed at.
//!
//! A browser download can be recorded and queued in one message. The extension
//! uses that confirmation to cancel the browser's own copy, so a daemon that
//! does not advertise the capability is left to finish the download itself.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::CaptureError;

/// The protocol version this build speaks.
pub const PROTOCOL_VERSION: u32 = 3;

/// Capability name for recording and queueing a browser download in one step.
pub const FEATURE_BROWSER_DOWNLOAD: &str = "browser_download";

pub const FEATURE_BROWSER_SESSION: &str = "browser_session";

/// Largest message accepted, in bytes.
pub use crate::websocket::MAX_MESSAGE_BYTES;

/// One downloadable format shown by the browser player control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaFormat {
    pub label: String,
    /// Heading that groups qualities sharing the same audio rendition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub details: String,
    pub format: String,
}

/// Live state of a browser-created download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureDownloadStatus {
    pub id: u64,
    pub name: String,
    pub state: String,
    pub written: u64,
    pub total: Option<u64>,
    pub failure: Option<String>,
    /// Origin of the download request, for display in the browser window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Folder the download is saved to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    /// Final path once the download has completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

/// A request header the browser sent. `Debug` hides the value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedHeader {
    pub name: String,
    pub value: String,
}

impl fmt::Debug for CapturedHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapturedHeader")
            .field("name", &self.name)
            .field("value", &"[REDACTED]")
            .finish()
    }
}

/// Why a report was not turned into a candidate.
///
/// The reasons are stable strings so the extension can show its own message
/// for each one: the desktop and the extension are versioned separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// The resource URL is not an absolute `http` or `https` URL.
    UnsupportedUrl,
    /// The source document contains no media this build can download.
    UnsupportedMedia,
    /// The report is one segment of a segmented stream, not the stream itself.
    SegmentStream,
    /// No extractor is available for the page that supplied the source.
    UnsupportedSource,
    /// The page has no captured presentation to download.
    NoCapture,
    /// The requested daemon download does not exist.
    NoDownload,
    /// The daemon is not ready to accept the requested download.
    CaptureUnavailable,
    /// The extension speaks a protocol this build does not.
    UnsupportedVersion,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::UnsupportedUrl => "the resource URL is not an absolute HTTP URL",
            Self::UnsupportedMedia => "the source document contains no downloadable media",
            Self::SegmentStream => "the report is a stream segment, not a stream",
            Self::UnsupportedSource => "the page source is not supported",
            Self::NoCapture => "the page has no captured media",
            Self::NoDownload => "the download does not exist",
            Self::CaptureUnavailable => "the capture service is unavailable",
            Self::UnsupportedVersion => "the extension speaks a newer protocol",
        };

        f.write_str(reason)
    }
}

/// A message from the extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClientMessage {
    /// The first message on every connection.
    Hello {
        /// The protocol version the extension speaks.
        version: u32,
        /// The pairing token the user pasted into the extension.
        token: String,
        /// The extension build, for diagnostics.
        agent: String,
    },

    /// A resource the extension detected.
    Candidate {
        /// The resource URL, absolute and `http` or `https`.
        url: String,
        /// The response content type, when the extension saw one.
        #[serde(default)]
        content_type: Option<String>,
        /// The complete response length, when the browser declared one.
        #[serde(default)]
        size_bytes: Option<u64>,
        /// The page the resource was found on.
        page_url: String,
        /// The page title, when the extension has one.
        #[serde(default)]
        page_title: Option<String>,
        /// The filename the browser suggested, when it has one.
        #[serde(default)]
        filename: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        headers: Vec<CapturedHeader>,
    },

    /// A browser download the extension wants Gunda to take over.
    ///
    /// The daemon records the report and queues a download before answering.
    /// The extension sends this only after the user confirms in its start
    /// window; the browser's own copy has already been cancelled by then.
    DownloadBrowser {
        /// The resource URL, absolute and `http` or `https`.
        url: String,
        /// The response content type, when the extension saw one.
        #[serde(default)]
        content_type: Option<String>,
        /// The complete response length, when the browser declared one.
        #[serde(default)]
        size_bytes: Option<u64>,
        /// The page the resource was found on.
        page_url: String,
        /// The page title, when the extension has one.
        #[serde(default)]
        page_title: Option<String>,
        /// The filename the browser suggested, when it has one.
        #[serde(default)]
        filename: Option<String>,
        /// A destination chosen by the extension, when it has one.
        #[serde(default)]
        directory: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        headers: Vec<CapturedHeader>,
    },

    /// A bounded page response for daemon-side extraction.
    Source {
        /// The response URL, used to attribute extraction failures.
        source_url: String,
        /// The page the response belongs to.
        page_url: String,
        /// The page title, when the extension has one.
        #[serde(default)]
        page_title: Option<String>,
        /// Parsed JSON, already bounded by the message limit.
        document: Value,
    },

    /// Queues a captured presentation for one page.
    DownloadPage {
        /// The page whose media should be downloaded.
        page_url: String,
        /// The exact capture chosen by the format list, when known.
        #[serde(default)]
        capture_id: Option<u64>,
        /// The selected format from [`ServerMessage::PageFormats`].
        #[serde(default)]
        format: Option<String>,
        /// Destination folder chosen in the browser download window.
        #[serde(default)]
        directory: Option<String>,
        /// Preferred output filename chosen in the browser download window.
        #[serde(default)]
        filename: Option<String>,
    },

    /// Lists the formats captured for one page.
    ListFormats {
        /// The page whose formats should be listed.
        page_url: String,
    },

    /// Reads the progress of a browser-created download.
    DownloadStatus {
        /// Daemon download identifier.
        id: u64,
    },
}

/// A message to the extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServerMessage {
    /// The greeting was accepted and the channel is live.
    Ready {
        /// The protocol version the desktop speaks.
        version: u32,
        /// Optional capabilities this daemon offers.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
    },
    /// The report is now a candidate.
    Accepted {
        /// The candidate's identifier.
        id: u64,
    },
    /// The report matched a candidate that was already recorded.
    Duplicate {
        /// The candidate's identifier.
        id: u64,
    },
    /// Extracted presentations stored from one source document.
    Recorded {
        accepted: Vec<u64>,
        duplicates: Vec<u64>,
    },
    /// A page download was queued by the daemon.
    DownloadQueued { id: u64 },
    /// Formats available for the player control on one page.
    PageFormats {
        capture_id: u64,
        formats: Vec<MediaFormat>,
        directory: Option<String>,
        filename: Option<String>,
    },
    /// Formats could not be listed for the requested page.
    FormatsUnavailable { reason: Refusal },
    /// A requested page download could not be queued.
    DownloadUnavailable { reason: Refusal },
    /// Current progress of a browser-created download.
    DownloadStatus { status: CaptureDownloadStatus },
    /// The requested download status could not be read.
    DownloadStatusUnavailable { reason: Refusal },
    /// The report was refused, with a stable reason.
    Refused {
        /// Why the report was refused.
        reason: Refusal,
    },
    /// The message could not be read at all.
    Malformed {
        /// A description of the problem, always one of this crate's strings.
        reason: String,
    },
}

/// Parses one message from the extension.
///
/// The size limit is enforced here as well as in the transport so that a caller
/// driving this function directly cannot be made to parse an unbounded string.
pub fn parse_client_message(text: &str) -> Result<ClientMessage, CaptureError> {
    if text.len() > MAX_MESSAGE_BYTES {
        return Err(CaptureError::Protocol("the message was too large"));
    }

    serde_json::from_str(text)
        .map_err(|_| CaptureError::Protocol("the message was not valid protocol JSON"))
}

/// Encodes one message for the extension.
///
/// Encoding this crate's own types cannot fail; the fallback keeps the
/// signature total rather than panicking inside a connection task.
#[must_use]
pub fn encode_server_message(message: &ServerMessage) -> String {
    serde_json::to_string(message).unwrap_or_else(|_| {
        String::from(r#"{"kind":"malformed","reason":"the message could not be encoded"}"#)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ClientMessage, MAX_MESSAGE_BYTES, Refusal, ServerMessage, encode_server_message,
        parse_client_message,
    };

    #[test]
    fn parses_a_greeting() {
        let message = parse_client_message(
            r#"{"kind":"hello","version":3,"token":"aabb","agent":"gunda-extension"}"#,
        )
        .expect("the greeting is valid");

        assert_eq!(
            message,
            ClientMessage::Hello {
                version: 3,
                token: "aabb".to_owned(),
                agent: "gunda-extension".to_owned(),
            }
        );
    }

    #[test]
    fn parses_a_candidate_without_optional_fields() {
        let message = parse_client_message(
            r#"{"kind":"candidate","url":"https://cdn.example/x.m3u8","page_url":"https://example/watch"}"#,
        )
        .expect("the report is valid");

        assert_eq!(
            message,
            ClientMessage::Candidate {
                url: "https://cdn.example/x.m3u8".to_owned(),
                content_type: None,
                size_bytes: None,
                page_url: "https://example/watch".to_owned(),
                page_title: None,
                filename: None,
                headers: Vec::new(),
            }
        );
    }

    #[test]
    fn parses_request_headers_and_hides_their_values_from_debug_output() {
        let message = parse_client_message(
            r#"{"kind":"candidate","url":"https://cdn.example/x.mp4","page_url":"https://example/watch","headers":[{"name":"Cookie","value":"session=secret"}]}"#,
        )
        .expect("the report is valid");

        let ClientMessage::Candidate { headers, .. } = &message else {
            panic!("the message is a candidate");
        };
        assert_eq!(headers[0].value, "session=secret");
        assert!(!format!("{message:?}").contains("secret"));
    }

    #[test]
    fn parses_a_suggested_filename() {
        let message = parse_client_message(
            r#"{"kind":"candidate","url":"https://cdn.example/report","content_type":"application/pdf","page_url":"https://example/files","filename":"Quarterly report.pdf"}"#,
        )
        .expect("the report is valid");

        let ClientMessage::Candidate { filename, .. } = message else {
            panic!("the message is a candidate");
        };

        assert_eq!(filename.as_deref(), Some("Quarterly report.pdf"));
    }

    #[test]
    fn ignores_fields_a_newer_extension_adds() {
        let message = parse_client_message(
            r#"{"kind":"candidate","url":"https://cdn.example/x.mp4","page_url":"https://example/watch","duration_ms":120000}"#,
        )
        .expect("o unknown fields must not break an older build");

        let ClientMessage::Candidate { url, .. } = message else {
            panic!("the message is a report");
        };

        assert_eq!(url, "https://cdn.example/x.mp4");
    }

    #[test]
    fn parses_a_bounded_source_document() {
        let message = parse_client_message(
            r#"{"kind":"source","source_url":"https://example.com/api","page_url":"https://example.com/watch","document":{"media":{"video_url":"https://cdn.example/movie.mp4"}}}"#,
        )
        .expect("the source is valid");

        let ClientMessage::Source {
            source_url,
            document,
            ..
        } = message
        else {
            panic!("the message is a source");
        };

        assert_eq!(source_url, "https://example.com/api");
        assert_eq!(
            document["media"]["video_url"],
            "https://cdn.example/movie.mp4"
        );
    }

    #[test]
    fn parses_a_browser_download_request() {
        let message = parse_client_message(
            r#"{"kind":"download_browser","url":"https://cdn.example/report","content_type":"application/pdf","page_url":"https://example/files","filename":"report.pdf"}"#,
        )
        .expect("the request is valid");

        assert_eq!(
            message,
            ClientMessage::DownloadBrowser {
                url: "https://cdn.example/report".into(),
                content_type: Some("application/pdf".into()),
                size_bytes: None,
                page_url: "https://example/files".into(),
                page_title: None,
                filename: Some("report.pdf".into()),
                directory: None,
                headers: Vec::new(),
            }
        );
    }

    #[test]
    fn parses_a_page_download_request() {
        let message = parse_client_message(
            r#"{"kind":"download_page","page_url":"https://www.instagram.com/reels/example/"}"#,
        )
        .expect("the request is valid");

        assert_eq!(
            message,
            ClientMessage::DownloadPage {
                page_url: "https://www.instagram.com/reels/example/".into(),
                capture_id: None,
                format: None,
                directory: None,
                filename: None,
            }
        );
    }

    #[test]
    fn parses_a_page_download_for_an_exact_capture() {
        let message = parse_client_message(
            r#"{"kind":"download_page","page_url":"https://example.com/watch","capture_id":7,"format":"best"}"#,
        )
        .expect("the request is valid");

        assert_eq!(
            message,
            ClientMessage::DownloadPage {
                page_url: "https://example.com/watch".into(),
                capture_id: Some(7),
                format: Some("best".into()),
                directory: None,
                filename: None,
            }
        );
    }

    #[test]
    fn parses_a_format_list_request() {
        let message = parse_client_message(
            r#"{"kind":"list_formats","page_url":"https://www.instagram.com/reels/example/"}"#,
        )
        .expect("the request is valid");

        assert_eq!(
            message,
            ClientMessage::ListFormats {
                page_url: "https://www.instagram.com/reels/example/".into(),
            }
        );
    }

    #[test]
    fn parses_a_download_status_request() {
        let message =
            parse_client_message(r#"{"kind":"download_status","id":42}"#).expect("valid status");

        assert_eq!(message, ClientMessage::DownloadStatus { id: 42 });
    }

    #[test]
    fn refuses_an_unknown_kind() {
        let error = parse_client_message(r#"{"kind":"teleport"}"#).expect_err("unknown kinds fail");

        assert!(error.to_string().contains("protocol"));
    }

    #[test]
    fn refuses_text_that_is_not_json() {
        assert!(parse_client_message("hello there").is_err());
        assert!(parse_client_message("").is_err());
    }

    #[test]
    fn refuses_a_message_over_the_size_limit() {
        let oversized = format!(
            r#"{{"kind":"hello","version":1,"token":"{}","agent":"a"}}"#,
            "0".repeat(MAX_MESSAGE_BYTES)
        );

        assert!(parse_client_message(&oversized).is_err());
    }

    #[test]
    fn encodes_server_messages_as_stable_json() {
        assert_eq!(
            encode_server_message(&ServerMessage::Ready {
                version: 3,
                features: Vec::new(),
            }),
            r#"{"kind":"ready","version":3}"#
        );
        assert_eq!(
            encode_server_message(&ServerMessage::Ready {
                version: 3,
                features: vec![String::from("browser_download")],
            }),
            r#"{"kind":"ready","version":3,"features":["browser_download"]}"#
        );
        assert_eq!(
            encode_server_message(&ServerMessage::Accepted { id: 3 }),
            r#"{"kind":"accepted","id":3}"#
        );
        assert_eq!(
            encode_server_message(&ServerMessage::Duplicate { id: 3 }),
            r#"{"kind":"duplicate","id":3}"#
        );
        assert_eq!(
            encode_server_message(&ServerMessage::Refused {
                reason: Refusal::SegmentStream
            }),
            r#"{"kind":"refused","reason":"segment_stream"}"#
        );
        assert_eq!(
            encode_server_message(&ServerMessage::Recorded {
                accepted: vec![4],
                duplicates: vec![2],
            }),
            r#"{"kind":"recorded","accepted":[4],"duplicates":[2]}"#
        );
        assert_eq!(
            encode_server_message(&ServerMessage::DownloadQueued { id: 5 }),
            r#"{"kind":"download_queued","id":5}"#
        );
    }
}
