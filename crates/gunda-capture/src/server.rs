//! The loopback listener the extension connects to. It alone changes the
//! catalog; connections send it their reports.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};
use tracing::debug;
use url::Url;

use gunda_core::download::ResourceKind;

use crate::candidate::{
    Candidate, CandidateId, Catalog, DEFAULT_CAPACITY, Recorded, Report, SavedCandidate,
};
use crate::error::CaptureError;
use crate::extractor;
use crate::pairing::PairingToken;
use crate::protocol::{
    CaptureDownloadStatus, ClientMessage, FEATURE_BROWSER_DOWNLOAD, FEATURE_BROWSER_SESSION,
    FEATURE_PLAYBACK_SESSION, MediaFormat, PROTOCOL_VERSION, Refusal, ServerMessage, SiteHeaders,
    encode_server_message, parse_client_message,
};
use crate::websocket::WebSocket;

/// The path the extension connects to.
pub const DEFAULT_PATH: &str = "/capture";

/// How long a client has to complete the handshake, or to greet.
const GREETING_DEADLINE: Duration = Duration::from_secs(10);

// When full, the connection idle longest is closed: a browser can leak sockets.
const MAX_CONNECTIONS: usize = 8;

const SUBMISSION_CAPACITY: usize = 64;

const COMMAND_CAPACITY: usize = 16;

const EXPIRY_INTERVAL: Duration = Duration::from_secs(10 * 60);

const MAX_PLAYBACK_SESSION_BYTES: usize = 64 * 1024;

/// The origin schemes a browser extension uses.
const EXTENSION_SCHEMES: [&str; 3] = [
    "chrome-extension://",
    "moz-extension://",
    "safari-web-extension://",
];

/// An instruction for the running listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureCommand {
    /// Forget every candidate.
    Clear,
    /// Forget one candidate.
    Remove(CandidateId),
}

/// A report on its way to the catalog, with the sender that acknowledges it.
type Submission = (Report, oneshot::Sender<Recorded>);

struct Connection {
    task: JoinHandle<()>,
    activity: Activity,
}

#[derive(Clone)]
struct Activity {
    started: Instant,
    last_ms: Arc<AtomicU64>,
}

impl Activity {
    #[must_use]
    fn new(started: Instant) -> Self {
        let activity = Self {
            started,
            last_ms: Arc::new(AtomicU64::new(0)),
        };
        activity.touch();
        activity
    }

    fn touch(&self) {
        let elapsed = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_ms.store(elapsed, Ordering::Relaxed);
    }

    #[must_use]
    fn last_ms(&self) -> u64 {
        self.last_ms.load(Ordering::Relaxed)
    }
}

/// Formats returned by the daemon for one page capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatsResponse {
    pub capture_id: CandidateId,
    pub formats: Vec<MediaFormat>,
    pub directory: Option<String>,
    pub filename: Option<String>,
}

/// One event delivered to the daemon that owns the capture handle.
pub enum CaptureEvent {
    /// The candidate catalog changed.
    Changed,
    /// The extension requested formats for the newest presentation on one page.
    FormatsRequested {
        candidate: Box<Candidate>,
        reply: oneshot::Sender<Result<FormatsResponse, Refusal>>,
    },
    /// The extension requested one format of the newest presentation on a page.
    DownloadRequested {
        candidate: Box<Candidate>,
        format: Option<String>,
        directory: Option<String>,
        filename: Option<String>,
        reply: oneshot::Sender<Result<u64, Refusal>>,
    },
    /// The extension requested progress for one daemon download.
    StatusRequested {
        id: u64,
        reply: oneshot::Sender<Result<CaptureDownloadStatus, Refusal>>,
    },
    /// A page's player sent a SABR request. The body is a credential.
    PlaybackSession { url: Url, body: Vec<u8> },
}

enum CaptureRequest {
    Formats {
        page_url: Url,
        reply: oneshot::Sender<Result<FormatsResponse, Refusal>>,
    },
    Download {
        page_url: Url,
        capture_id: Option<u64>,
        format: Option<String>,
        directory: Option<String>,
        filename: Option<String>,
        reply: oneshot::Sender<Result<u64, Refusal>>,
    },
    Status {
        id: u64,
        reply: oneshot::Sender<Result<CaptureDownloadStatus, Refusal>>,
    },
    Session {
        url: Url,
        body: Vec<u8>,
    },
}

/// A snapshot of the capture catalog, published after every change.
#[derive(Debug, Clone, Default)]
pub struct CatalogView {
    candidates: Arc<[Candidate]>,
}

impl CatalogView {
    fn of(candidates: &[Candidate]) -> Self {
        Self {
            candidates: Arc::from(candidates),
        }
    }

    /// The candidates, newest first.
    #[must_use]
    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// Finds a candidate by identifier.
    #[must_use]
    pub fn get(&self, id: CandidateId) -> Option<&Candidate> {
        self.candidates
            .iter()
            .find(|candidate| candidate.id() == id)
    }
}

/// The running capture listener.
pub struct CaptureServer {
    listener: TcpListener,
    token: Arc<PairingToken>,
    catalog: Catalog,
    updates: watch::Sender<CatalogView>,
    commands: mpsc::Receiver<CaptureCommand>,
    capture_requests: mpsc::Receiver<CaptureRequest>,
    request_captures: mpsc::Sender<CaptureRequest>,
    events: mpsc::UnboundedSender<CaptureEvent>,
}

impl CaptureServer {
    /// Binds the listener on an unused loopback port.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError::Bind`] if no port can be bound.
    pub async fn bind(token: PairingToken) -> Result<(Self, CaptureHandle), CaptureError> {
        Self::bind_to(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), token).await
    }

    /// Binds the listener on a specific address.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError::Bind`] if the address cannot be bound.
    pub async fn bind_to(
        address: SocketAddr,
        token: PairingToken,
    ) -> Result<(Self, CaptureHandle), CaptureError> {
        let listener = TcpListener::bind(address)
            .await
            .map_err(|error| CaptureError::Bind(error.kind()))?;
        let address = listener
            .local_addr()
            .map_err(|error| CaptureError::Bind(error.kind()))?;

        let (updates, view) = watch::channel(CatalogView::default());
        let (commands, incoming) = mpsc::channel(COMMAND_CAPACITY);
        let (download_commands, download_incoming) = mpsc::channel(COMMAND_CAPACITY);
        let (events, event_events) = mpsc::unbounded_channel();

        let token = Arc::new(token);

        let server = Self {
            listener,
            token: Arc::clone(&token),
            catalog: Catalog::new(DEFAULT_CAPACITY),
            updates,
            commands: incoming,
            capture_requests: download_incoming,
            request_captures: download_commands.clone(),
            events,
        };

        let handle = CaptureHandle {
            address,
            token,
            view,
            commands,
            events: Arc::new(Mutex::new(event_events)),
        };

        Ok((server, handle))
    }

    /// Starts from candidates saved by an earlier run.
    pub fn restore(&mut self, saved: Vec<SavedCandidate>) {
        self.catalog.restore(saved, SystemTime::now());
        self.publish();
    }

    /// Serves connections until every [`CaptureHandle`] is dropped.
    pub async fn run(mut self) {
        let started = Instant::now();
        let mut connections: Vec<Connection> = Vec::new();
        let (submissions, mut reports) = mpsc::channel::<Submission>(SUBMISSION_CAPACITY);
        let mut expiry = tokio::time::interval(EXPIRY_INTERVAL);

        loop {
            tokio::select! {
                _ = expiry.tick() => {
                    if self.catalog.expire(SystemTime::now()) {
                        self.publish();
                    }
                }
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, peer)) => {
                        connections.retain(|connection| !connection.task.is_finished());
                        if connections.len() >= MAX_CONNECTIONS
                            && let Some(idle) = connections
                                .iter()
                                .enumerate()
                                .min_by_key(|(_, connection)| connection.activity.last_ms())
                                .map(|(index, _)| index)
                        {
                            debug!(%peer, open = MAX_CONNECTIONS, "closed the idlest capture connection");
                            connections.swap_remove(idle).task.abort();
                        }

                        let token = Arc::clone(&self.token);
                        let submissions = submissions.clone();
                        let download_commands = self.request_captures.clone();
                        let activity = Activity::new(started);
                        let touched = activity.clone();

                        let task = tokio::spawn(async move {
                            if let Err(error) = converse(
                                stream,
                                &token,
                                &submissions,
                                &download_commands,
                                &touched,
                            )
                            .await
                            {
                                debug!(%error, "a capture connection ended");
                            }
                        });
                        connections.push(Connection { task, activity });
                    }
                    Err(error) => debug!(%error, "the capture listener could not accept a connection"),
                },
                Some((report, recorded)) = reports.recv() => {
                    let _ = recorded.send(self.catalog.record(report));
                    self.publish();
                }
                Some(request) = self.capture_requests.recv() => {
                    if let CaptureRequest::Session { url, body } = request {
                        let _ = self.events.send(CaptureEvent::PlaybackSession { url, body });
                        continue;
                    }
                    if let CaptureRequest::Status { id, reply } = request {
                        if let Err(event) = self.events.send(CaptureEvent::StatusRequested {
                            id,
                            reply,
                        }) && let CaptureEvent::StatusRequested { reply, .. } = event.0 {
                            let _ = reply.send(Err(Refusal::CaptureUnavailable));
                        }
                        continue;
                    }

                    let page_url = match &request {
                        CaptureRequest::Formats { page_url, .. }
                        | CaptureRequest::Download { page_url, .. } => page_url,
                        CaptureRequest::Status { .. } | CaptureRequest::Session { .. } => {
                            unreachable!("status and sessions returned above")
                        }
                    };
                    let candidate = match &request {
                        // A start window names the capture it listed formats
                        // for, so a newer capture on the same page cannot
                        // replace the user's choice.
                        CaptureRequest::Download {
                            capture_id: Some(id),
                            ..
                        } => self.catalog.get(*id).cloned(),
                        CaptureRequest::Formats { .. }
                        | CaptureRequest::Download { .. }
                        | CaptureRequest::Status { .. }
                        | CaptureRequest::Session { .. } => {
                            page_candidate(self.catalog.candidates(), page_url).cloned()
                        }
                    };
                    match (candidate, request) {
                        (Some(candidate), CaptureRequest::Formats { reply, .. }) => {
                            if let Err(event) =
                                self.events.send(CaptureEvent::FormatsRequested {
                                    candidate: Box::new(candidate),
                                    reply,
                                })
                                && let CaptureEvent::FormatsRequested { reply, .. } = event.0
                            {
                                let _ = reply.send(Err(Refusal::CaptureUnavailable));
                            }
                        }
                        (
                            Some(candidate),
                            CaptureRequest::Download {
                                format,
                                directory,
                                filename,
                                reply,
                                ..
                            },
                        ) => {
                            if let Err(event) =
                                self.events.send(CaptureEvent::DownloadRequested {
                                    candidate: Box::new(candidate),
                                    format,
                                    directory,
                                    filename,
                                    reply,
                                })
                                && let CaptureEvent::DownloadRequested { reply, .. } = event.0
                            {
                                let _ = reply.send(Err(Refusal::CaptureUnavailable));
                            }
                        }
                        (None, CaptureRequest::Formats { reply, .. }) => {
                            let _ = reply.send(Err(Refusal::NoCapture));
                        }
                        (None, CaptureRequest::Download { reply, .. }) => {
                            let _ = reply.send(Err(Refusal::NoCapture));
                        }
                        (_, CaptureRequest::Status { .. } | CaptureRequest::Session { .. }) => {
                            unreachable!("status and sessions return before candidate lookup")
                        }
                    }
                }
                command = self.commands.recv() => match command {
                    Some(CaptureCommand::Clear) => {
                        self.catalog.clear();
                        self.publish();
                    }
                    Some(CaptureCommand::Remove(id)) => {
                        if self.catalog.remove(id) {
                            self.publish();
                        }
                    }
                    // Every handle is gone, so there is nobody left to serve.
                    None => break,
                },
            }
        }
    }

    /// Publishes the catalog to every reader.
    fn publish(&self) {
        self.updates
            .send_replace(CatalogView::of(self.catalog.candidates()));
    }
}

/// The desktop's end of the capture channel.
#[derive(Debug, Clone)]
pub struct CaptureHandle {
    address: SocketAddr,
    token: Arc<PairingToken>,
    view: watch::Receiver<CatalogView>,
    commands: mpsc::Sender<CaptureCommand>,
    events: Arc<Mutex<mpsc::UnboundedReceiver<CaptureEvent>>>,
}

impl CaptureHandle {
    /// The loopback address the extension connects to.
    #[must_use]
    pub const fn address(&self) -> SocketAddr {
        self.address
    }

    /// The URL the extension connects to.
    #[must_use]
    pub fn endpoint(&self) -> String {
        format!("ws://{}{DEFAULT_PATH}", self.address)
    }

    /// The token the user pastes into the extension.
    #[must_use]
    pub fn token(&self) -> &PairingToken {
        &self.token
    }

    /// The catalog as it stands.
    #[must_use]
    pub fn view(&self) -> CatalogView {
        self.view.borrow().clone()
    }

    /// Waits until the catalog changes.
    ///
    /// # Errors
    ///
    /// Returns an error once the listener has stopped.
    pub async fn changed(&mut self) -> Result<(), CaptureError> {
        self.view
            .changed()
            .await
            .map_err(|_| CaptureError::Protocol("the capture listener stopped"))
    }

    /// Waits for the next catalog or download event.
    ///
    /// # Errors
    ///
    /// Returns an error once the listener has stopped.
    pub async fn next_event(&mut self) -> Result<CaptureEvent, CaptureError> {
        let events = Arc::clone(&self.events);
        let capture_event = async move {
            let mut events = events.lock().await;
            events.recv().await
        };

        tokio::select! {
            changed = self.view.changed() => {
                changed.map_err(|_| CaptureError::Protocol("the capture listener stopped"))?;
                Ok(CaptureEvent::Changed)
            }
            event = capture_event => event
                .ok_or(CaptureError::Protocol("the capture event channel stopped")),
        }
    }

    /// Forgets every candidate.
    ///
    /// # Errors
    ///
    /// Returns an error once the listener has stopped.
    pub async fn clear(&self) -> Result<(), CaptureError> {
        self.send(CaptureCommand::Clear).await
    }

    /// Forgets one candidate.
    ///
    /// # Errors
    ///
    /// Returns an error once the listener has stopped.
    pub async fn remove(&self, id: CandidateId) -> Result<(), CaptureError> {
        self.send(CaptureCommand::Remove(id)).await
    }

    async fn send(&self, command: CaptureCommand) -> Result<(), CaptureError> {
        self.commands
            .send(command)
            .await
            .map_err(|_| CaptureError::Protocol("the capture listener stopped"))
    }
}

/// Serves one connection: greet, then record reports until it closes.
async fn converse(
    stream: TcpStream,
    token: &PairingToken,
    submissions: &mpsc::Sender<Submission>,
    download_commands: &mpsc::Sender<CaptureRequest>,
    activity: &Activity,
) -> Result<(), CaptureError> {
    let mut socket = WebSocket::new(stream);

    let handshake = timeout(GREETING_DEADLINE, socket.accept())
        .await
        .map_err(|_| CaptureError::Protocol("the handshake did not arrive in time"))??;

    if handshake.path() != DEFAULT_PATH {
        return Err(CaptureError::Protocol(
            "the request path is not the capture path",
        ));
    }

    if !origin_allowed(handshake.origin()) {
        return Err(CaptureError::Protocol(
            "the connection did not come from an extension",
        ));
    }

    let greeting = timeout(GREETING_DEADLINE, socket.receive())
        .await
        .map_err(|_| CaptureError::Protocol("the greeting did not arrive in time"))??;
    let greeting = greeting.ok_or(CaptureError::Protocol("the client closed before greeting"))?;

    match parse_client_message(&greeting)? {
        ClientMessage::Hello {
            version,
            token: offered,
            ..
        } => {
            if version > PROTOCOL_VERSION {
                respond(
                    &mut socket,
                    ServerMessage::Refused {
                        reason: Refusal::UnsupportedVersion,
                    },
                )
                .await?;
                socket.close().await?;

                return Ok(());
            }

            if !token.matches(&offered) {
                // A client without the token is not told why it was refused.
                return Err(CaptureError::Protocol("the pairing token did not match"));
            }

            debug!("a capture client connected");
        }
        ClientMessage::Candidate { .. }
        | ClientMessage::DownloadBrowser { .. }
        | ClientMessage::Source { .. }
        | ClientMessage::DownloadPage { .. }
        | ClientMessage::ListFormats { .. }
        | ClientMessage::DownloadStatus { .. }
        | ClientMessage::PlaybackSession { .. } => {
            respond(
                &mut socket,
                ServerMessage::Malformed {
                    reason: String::from("the first message must be a greeting"),
                },
            )
            .await?;
            socket.close().await?;

            return Ok(());
        }
    }

    respond(
        &mut socket,
        ServerMessage::Ready {
            version: PROTOCOL_VERSION,
            features: vec![
                String::from(FEATURE_BROWSER_DOWNLOAD),
                String::from(FEATURE_BROWSER_SESSION),
                String::from(FEATURE_PLAYBACK_SESSION),
            ],
        },
    )
    .await?;

    loop {
        let Some(text) = socket.receive().await? else {
            return Ok(());
        };
        activity.touch();

        let response = match parse_client_message(&text) {
            Ok(ClientMessage::Candidate {
                url,
                content_type,
                size_bytes,
                page_url,
                page_title,
                filename,
                headers,
            }) => match Report::new(
                &url,
                content_type.as_deref(),
                &page_url,
                page_title.as_deref(),
            )
            .map(|report| {
                report
                    .with_filename(filename.as_deref())
                    .with_size_bytes(size_bytes)
                    .with_headers(&headers)
            }) {
                Ok(report) => match submit(submissions, report).await? {
                    Recorded {
                        duplicate: true,
                        id,
                        ..
                    } => ServerMessage::Duplicate { id },
                    Recorded { id, .. } => ServerMessage::Accepted { id },
                },
                Err(reason) => ServerMessage::Refused { reason },
            },
            Ok(ClientMessage::DownloadBrowser {
                url,
                content_type,
                size_bytes,
                page_url,
                page_title,
                filename,
                directory,
                headers,
            }) => {
                let report = Report::new(
                    &url,
                    content_type.as_deref(),
                    &page_url,
                    page_title.as_deref(),
                )
                .map(|report| {
                    report
                        .with_filename(filename.as_deref())
                        .with_size_bytes(size_bytes)
                        .with_headers(&headers)
                });

                match report {
                    Ok(report) => {
                        let recorded = submit(submissions, report).await?;
                        let page_url = Url::parse(&page_url).map_err(|_| {
                            CaptureError::Protocol("the page URL could not be read")
                        })?;

                        match request_download(
                            download_commands,
                            page_url,
                            Some(recorded.id),
                            None,
                            directory,
                            filename,
                        )
                        .await?
                        {
                            Ok(id) => ServerMessage::DownloadQueued { id },
                            Err(reason) => ServerMessage::DownloadUnavailable { reason },
                        }
                    }
                    Err(reason) => ServerMessage::DownloadUnavailable { reason },
                }
            }
            Ok(ClientMessage::Source {
                source_url,
                page_url,
                page_title,
                document,
                headers,
            }) => match source_reports(
                &source_url,
                &page_url,
                page_title.as_deref(),
                &document,
                &headers,
            ) {
                Ok(reports) => {
                    let mut accepted = Vec::with_capacity(reports.len());
                    let mut duplicates = Vec::with_capacity(reports.len());

                    for report in reports {
                        let recorded = submit(submissions, report).await?;
                        if recorded.duplicate {
                            duplicates.push(recorded.id);
                        } else {
                            accepted.push(recorded.id);
                        }
                    }

                    ServerMessage::Recorded {
                        accepted,
                        duplicates,
                    }
                }
                Err(reason) => ServerMessage::Refused { reason },
            },
            Ok(ClientMessage::DownloadPage {
                page_url,
                capture_id,
                format,
                directory,
                filename,
            }) => {
                let page_url = Url::parse(&page_url).map_err(|_| Refusal::UnsupportedUrl);
                match page_url {
                    Ok(page_url) => {
                        match request_download(
                            download_commands,
                            page_url,
                            capture_id,
                            format,
                            directory,
                            filename,
                        )
                        .await?
                        {
                            Ok(id) => ServerMessage::DownloadQueued { id },
                            Err(reason) => ServerMessage::DownloadUnavailable { reason },
                        }
                    }
                    Err(reason) => ServerMessage::DownloadUnavailable { reason },
                }
            }
            Ok(ClientMessage::ListFormats { page_url }) => {
                let page_url = Url::parse(&page_url).map_err(|_| Refusal::UnsupportedUrl);
                match page_url {
                    Ok(page_url) => match request_formats(download_commands, page_url).await? {
                        Ok(formats) => ServerMessage::PageFormats {
                            capture_id: formats.capture_id,
                            formats: formats.formats,
                            directory: formats.directory,
                            filename: formats.filename,
                        },
                        Err(reason) => ServerMessage::FormatsUnavailable { reason },
                    },
                    Err(reason) => ServerMessage::FormatsUnavailable { reason },
                }
            }
            Ok(ClientMessage::DownloadStatus { id }) => {
                match request_status(download_commands, id).await? {
                    Ok(status) => ServerMessage::DownloadStatus { status },
                    Err(reason) => ServerMessage::DownloadStatusUnavailable { reason },
                }
            }
            Ok(ClientMessage::PlaybackSession { url, body }) => {
                match playback_session(&url, &body) {
                    Some((url, body)) => {
                        download_commands
                            .send(CaptureRequest::Session { url, body })
                            .await
                            .map_err(|_| {
                                CaptureError::Protocol("the capture listener is unavailable")
                            })?;
                        ServerMessage::PlaybackSessionNoted
                    }
                    None => ServerMessage::Refused {
                        reason: Refusal::UnsupportedUrl,
                    },
                }
            }
            Ok(ClientMessage::Hello { .. }) => ServerMessage::Malformed {
                reason: String::from("the greeting was already sent"),
            },
            Err(CaptureError::Protocol(reason)) => ServerMessage::Malformed {
                reason: reason.to_owned(),
            },
            Err(_) => ServerMessage::Malformed {
                reason: String::from("the message could not be read"),
            },
        };

        respond(&mut socket, response).await?;
    }
}

/// Picks the capture a page lookup refers to.
///
/// Instagram and Facebook load posts before the user opens them, so a capture
/// recorded on another page of the site still matches the post it describes.
fn page_candidate<'a>(candidates: &'a [Candidate], page_url: &Url) -> Option<&'a Candidate> {
    let media_key = page_media_key(page_url);
    let same_media = |candidate: &Candidate| {
        media_key.is_some() && candidate.media_key() == media_key.as_deref()
    };

    candidates
        .iter()
        .filter(|candidate| same_media(candidate) || same_page(candidate.page_url(), page_url))
        .max_by_key(|candidate| (same_media(candidate), page_candidate_score(candidate)))
}

/// Names the post a social page shows, in the form the extractor records.
fn page_media_key(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let segments = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let after = |names: &[&str]| {
        segments
            .windows(2)
            .find(|pair| names.contains(&pair[0]))
            .map(|pair| pair[1])
    };

    if host == "instagram.com" || host.ends_with(".instagram.com") {
        return after(&["p", "reel", "reels", "tv"]).map(|code| format!("instagram:{code}"));
    }

    if host == "facebook.com" || host.ends_with(".facebook.com") {
        let id = if segments.first() == Some(&"watch") {
            url.query_pairs()
                .find(|(name, _)| name == "v")
                .map(|(_, value)| value.into_owned())
        } else if segments.contains(&"videos") {
            segments.last().map(|segment| (*segment).to_owned())
        } else {
            after(&["reel"]).map(str::to_owned)
        };
        return id
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
            .map(|id| format!("facebook:{id}"));
    }

    if host == "reddit.com" || host.ends_with(".reddit.com") {
        return after(&["comments"])
            .filter(|id| id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
            .map(|id| format!("reddit:{id}"));
    }

    None
}

fn same_page(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
        && left.path() == right.path()
        && page_query_key(left) == page_query_key(right)
}

fn page_query_key(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host == "youtube.com" || host.ends_with(".youtube.com") {
        return url
            .query_pairs()
            .find(|(name, _)| name == "v")
            .map_or_else(String::new, |(_, value)| value.into_owned());
    }
    // X adds share fields such as `s` and `t`, and rewrites them while the post loads.
    if host == "instagram.com"
        || host.ends_with(".instagram.com")
        || host == "x.com"
        || host.ends_with(".x.com")
        || host == "twitter.com"
        || host.ends_with(".twitter.com")
    {
        return String::new();
    }
    if host == "facebook.com" || host.ends_with(".facebook.com") {
        return url
            .query_pairs()
            .find(|(name, _)| name == "v")
            .map_or_else(String::new, |(_, value)| value.into_owned());
    }

    let mut parts = url
        .query_pairs()
        .filter(|(name, _)| {
            let name = name.to_ascii_lowercase();
            name != "t"
                && name != "si"
                && name != "feature"
                && name != "fbclid"
                && name != "gclid"
                && name != "igsh"
                && name != "igshid"
                && name != "rdid"
                && !name.starts_with("utm_")
        })
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>();
    parts.sort();
    parts.join("&")
}

fn page_candidate_score(candidate: &Candidate) -> (u8, u8, u64) {
    let url = candidate.url().as_str().to_ascii_lowercase();
    let variant_list = u8::from(candidate.variants().len() > 1);
    let media_rank = if url.contains("hls_variant") || url.contains("/master") {
        4
    } else if matches!(candidate.kind(), ResourceKind::Hls | ResourceKind::Dash) {
        3
    } else {
        1
    };

    (variant_list, media_rank, candidate.id())
}

async fn request_download(
    download_commands: &mpsc::Sender<CaptureRequest>,
    page_url: Url,
    capture_id: Option<u64>,
    format: Option<String>,
    directory: Option<String>,
    filename: Option<String>,
) -> Result<Result<u64, Refusal>, CaptureError> {
    let (acknowledge, acknowledged) = oneshot::channel();
    download_commands
        .send(CaptureRequest::Download {
            page_url,
            capture_id,
            format,
            directory,
            filename,
            reply: acknowledge,
        })
        .await
        .map_err(|_| CaptureError::Protocol("the capture listener is unavailable"))?;
    acknowledged
        .await
        .map_err(|_| CaptureError::Protocol("the capture listener is unavailable"))
}

async fn request_formats(
    download_commands: &mpsc::Sender<CaptureRequest>,
    page_url: Url,
) -> Result<Result<FormatsResponse, Refusal>, CaptureError> {
    let (acknowledge, acknowledged) = oneshot::channel();
    download_commands
        .send(CaptureRequest::Formats {
            page_url,
            reply: acknowledge,
        })
        .await
        .map_err(|_| CaptureError::Protocol("the capture listener is unavailable"))?;
    acknowledged
        .await
        .map_err(|_| CaptureError::Protocol("the capture listener is unavailable"))
}

async fn request_status(
    download_commands: &mpsc::Sender<CaptureRequest>,
    id: u64,
) -> Result<Result<CaptureDownloadStatus, Refusal>, CaptureError> {
    let (acknowledge, acknowledged) = oneshot::channel();
    download_commands
        .send(CaptureRequest::Status {
            id,
            reply: acknowledge,
        })
        .await
        .map_err(|_| CaptureError::Protocol("the capture listener is unavailable"))?;
    acknowledged
        .await
        .map_err(|_| CaptureError::Protocol("the capture listener is unavailable"))
}

fn playback_session(url: &str, body: &str) -> Option<(Url, Vec<u8>)> {
    let url = Url::parse(url).ok().filter(|url| url.scheme() == "https")?;
    if body.len() > MAX_PLAYBACK_SESSION_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let body = STANDARD.decode(body).ok()?;
    (!body.is_empty() && body.len() <= MAX_PLAYBACK_SESSION_BYTES).then_some((url, body))
}

fn source_reports(
    source_url: &str,
    page_url: &str,
    page_title: Option<&str>,
    document: &serde_json::Value,
    sites: &[SiteHeaders],
) -> Result<Vec<Report>, Refusal> {
    let source_url = Url::parse(source_url).map_err(|_| Refusal::UnsupportedUrl)?;
    let page_url = Url::parse(page_url).map_err(|_| Refusal::UnsupportedUrl)?;

    if page_url.cannot_be_a_base() {
        return Err(Refusal::UnsupportedUrl);
    }

    extractor::extract(&page_url, &source_url, document)?
        .into_iter()
        .map(|presentation| Report::from_extracted(presentation, &page_url, page_title, sites))
        .collect()
}

/// Hands a report to the listener and waits for the identifier.
async fn submit(
    submissions: &mpsc::Sender<Submission>,
    report: Report,
) -> Result<Recorded, CaptureError> {
    let (acknowledge, acknowledged) = oneshot::channel();

    submissions
        .send((report, acknowledge))
        .await
        .map_err(|_| CaptureError::Protocol("the capture catalog is gone"))?;

    acknowledged
        .await
        .map_err(|_| CaptureError::Protocol("the capture catalog is gone"))
}

/// Answers one message.
async fn respond(
    socket: &mut WebSocket<TcpStream>,
    message: ServerMessage,
) -> Result<(), CaptureError> {
    socket.send_text(&encode_server_message(&message)).await?;

    Ok(())
}

/// Whether a connection's origin may report captures.
///
/// Pages send their site origin and are refused even with the token. A client
/// without an origin is native and is judged by the token alone.
fn origin_allowed(origin: Option<&str>) -> bool {
    match origin {
        Some(origin) => EXTENSION_SCHEMES
            .iter()
            .any(|scheme| origin.starts_with(scheme)),
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use tokio::time::{Duration, timeout};
    use url::Url;

    use serde_json::json;

    use super::{
        CaptureHandle, CaptureServer, DEFAULT_PATH, page_candidate, page_media_key, source_reports,
    };
    use crate::candidate::{Catalog, Report};
    use crate::pairing::PairingToken;
    use crate::protocol::{CapturedHeader, ClientMessage, PROTOCOL_VERSION, SiteHeaders};
    use crate::test_client::TestClient;

    const EXTENSION_ORIGIN: &str = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";

    async fn listener() -> (CaptureServer, CaptureHandle) {
        CaptureServer::bind(PairingToken::generate().expect("randomness is available"))
            .await
            .expect("the listener binds")
    }

    fn page(url: &str) -> Url {
        Url::parse(url).expect("the test URL is valid")
    }

    fn record_source(catalog: &mut Catalog, page_url: &str, document: &serde_json::Value) {
        for report in source_reports(
            "https://example.com/api/graphql",
            page_url,
            None,
            document,
            &[],
        )
        .expect("the source has media")
        {
            catalog.record(report);
        }
    }

    #[test]
    fn a_source_video_gets_the_headers_sent_to_its_own_origin() {
        let header = |name: &str, value: &str| CapturedHeader {
            name: name.to_owned(),
            value: value.to_owned(),
        };
        let sites = [
            SiteHeaders {
                origin: String::from("https://other.example"),
                headers: vec![header("Cookie", "other=1")],
            },
            SiteHeaders {
                origin: String::from("https://cdn.example"),
                headers: vec![header("Referer", "https://player.example/")],
            },
        ];
        let document = json!({
            "sources": [
                {"src": "https://cdn.example/1/360.mp4", "quality": "360p"},
                {"src": "https://cdn.example/1/720.mp4", "quality": "720p"}
            ]
        });

        let mut catalog = Catalog::new(4);
        for report in source_reports(
            "https://player.example/video/1/",
            "https://site.example/watch/1.html",
            None,
            &document,
            &sites,
        )
        .expect("the source has media")
        {
            catalog.record(report);
        }

        let [candidate] = catalog.candidates() else {
            panic!("the qualities form one video");
        };
        let headers = candidate
            .request_headers()
            .iter()
            .map(|header| (header.name(), header.value()))
            .collect::<Vec<_>>();
        assert_eq!(headers, [("referer", "https://player.example/")]);
    }

    #[test]
    fn social_post_pages_name_their_media() {
        for (url, key) in [
            (
                "https://www.instagram.com/p/ABC123/",
                Some("instagram:ABC123"),
            ),
            (
                "https://www.instagram.com/reels/ABC123/",
                Some("instagram:ABC123"),
            ),
            (
                "https://www.instagram.com/someone/reel/ABC123/",
                Some("instagram:ABC123"),
            ),
            ("https://www.instagram.com/", None),
            (
                "https://www.facebook.com/watch/?v=4211",
                Some("facebook:4211"),
            ),
            ("https://www.facebook.com/reel/4211", Some("facebook:4211")),
            (
                "https://www.facebook.com/someone/videos/4211/",
                Some("facebook:4211"),
            ),
            ("https://www.facebook.com/someone", None),
            (
                "https://www.reddit.com/r/videos/comments/1abc/a_title/",
                Some("reddit:1abc"),
            ),
            ("https://www.reddit.com/r/videos/", None),
            ("https://example.com/p/ABC123/", None),
        ] {
            assert_eq!(page_media_key(&page(url)).as_deref(), key, "{url}");
        }
    }

    #[test]
    fn a_post_opened_from_the_feed_finds_media_captured_on_the_feed() {
        let mut catalog = Catalog::new(16);
        record_source(
            &mut catalog,
            "https://www.instagram.com/",
            &json!({ "items": [
                { "code": "FIRST", "video_versions": [{ "url": "https://cdn.example/first.mp4" }] },
                { "code": "SECOND", "video_versions": [{ "url": "https://cdn.example/second.mp4" }] }
            ]}),
        );

        let found = page_candidate(
            catalog.candidates(),
            &page("https://www.instagram.com/reel/FIRST/"),
        )
        .expect("the post's capture is found");

        assert_eq!(found.url().as_str(), "https://cdn.example/first.mp4");
    }

    #[test]
    fn a_post_page_prefers_its_own_media_over_others_loaded_there() {
        let mut catalog = Catalog::new(16);
        record_source(
            &mut catalog,
            "https://www.instagram.com/reels/FIRST/",
            &json!({ "items": [
                { "code": "FIRST", "video_versions": [{ "url": "https://cdn.example/first.mp4" }] }
            ]}),
        );
        record_source(
            &mut catalog,
            "https://www.instagram.com/reels/FIRST/",
            &json!({ "items": [
                { "code": "NEXT", "video_versions": [
                    { "url": "https://cdn.example/next-low.mp4", "width": 320, "height": 568 },
                    { "url": "https://cdn.example/next-high.mp4", "width": 720, "height": 1280 }
                ]}
            ]}),
        );

        let found = page_candidate(
            catalog.candidates(),
            &page("https://www.instagram.com/reels/FIRST/"),
        )
        .expect("the post's capture is found");

        assert_eq!(found.url().as_str(), "https://cdn.example/first.mp4");
    }

    #[test]
    fn a_facebook_reel_finds_its_own_video_among_preloaded_reels() {
        let mut catalog = Catalog::new(16);
        record_source(
            &mut catalog,
            "https://www.facebook.com/reel/41",
            &json!({ "items": [
                { "id": "41", "media": { "progressive_urls": [
                    { "progressive_url": "https://cdn.example/41.mp4", "metadata": { "quality": "HD" } }
                ]}},
                { "id": "42", "media": { "progressive_urls": [
                    { "progressive_url": "https://cdn.example/42.mp4", "metadata": { "quality": "HD" } }
                ]}}
            ]}),
        );

        for id in ["41", "42"] {
            let found = page_candidate(
                catalog.candidates(),
                &page(&format!("https://www.facebook.com/reel/{id}")),
            )
            .expect("the reel's capture is found");

            assert_eq!(
                found.url().as_str(),
                format!("https://cdn.example/{id}.mp4")
            );
            assert_eq!(found.variants().len(), 1);
        }
    }

    #[test]
    fn a_reddit_post_finds_its_feed_video_by_permalink_and_title() {
        let mut catalog = Catalog::new(16);
        let playlist = "https://v.redd.it/xyz/HLSPlaylist.m3u8?a=1";
        catalog.record(
            Report::new(
                playlist,
                None,
                "https://www.reddit.com/",
                Some("Reddit - The heart of the internet"),
            )
            .expect("the playlist is captured"),
        );
        record_source(
            &mut catalog,
            "https://www.reddit.com/",
            &json!({
                "id": "1abc",
                "permalink": "/r/videos/comments/1abc/a_dog/",
                "title": "A dog on a skateboard",
                "secure_media": { "reddit_video": { "hls_url": playlist } }
            }),
        );

        let found = page_candidate(
            catalog.candidates(),
            &page("https://www.reddit.com/r/videos/comments/1abc/a_dog/"),
        )
        .expect("the post's video is found");

        assert_eq!(found.url().as_str(), playlist);
        assert_eq!(found.page_title(), Some("A dog on a skateboard"));
        assert_eq!(catalog.len(), 1);
    }

    #[test]
    fn an_x_post_opened_from_a_share_link_finds_its_capture() {
        let mut catalog = Catalog::new(16);
        catalog.record(
            Report::new(
                "https://video.twimg.com/amplify_video/1/pl/master.m3u8",
                None,
                "https://x.com/someone/status/1?a=abc&s=20",
                None,
            )
            .expect("the playlist is captured"),
        );

        assert!(
            page_candidate(
                catalog.candidates(),
                &page("https://x.com/someone/status/1?s=20")
            )
            .is_some()
        );
        assert!(
            page_candidate(
                catalog.candidates(),
                &page("https://x.com/someone/status/2")
            )
            .is_none()
        );
    }

    #[test]
    fn another_post_does_not_match_a_capture_from_a_different_page() {
        let mut catalog = Catalog::new(16);
        record_source(
            &mut catalog,
            "https://www.instagram.com/",
            &json!({ "code": "FIRST", "video_versions": [{ "url": "https://cdn.example/first.mp4" }] }),
        );

        assert!(
            page_candidate(
                catalog.candidates(),
                &page("https://www.instagram.com/p/OTHER/"),
            )
            .is_none()
        );
    }

    /// Keeps a broken implementation from hanging the suite.
    async fn within<F: Future>(future: F) -> F::Output {
        timeout(Duration::from_secs(5), future)
            .await
            .expect("the test must not block")
    }

    /// Waits until the catalog satisfies a condition.
    async fn settle(handle: &mut CaptureHandle, condition: impl Fn(&super::CatalogView) -> bool) {
        within(async {
            while !condition(&handle.view()) {
                handle.changed().await.expect("the listener is running");
            }
        })
        .await;
    }

    fn greeting(token: &PairingToken) -> String {
        serde_json::to_string(&ClientMessage::Hello {
            version: PROTOCOL_VERSION,
            token: token.as_str().to_owned(),
            agent: String::from("gunda-capture-tests"),
        })
        .expect("the greeting encodes")
    }

    fn report(name: &str) -> String {
        format!(
            r#"{{"kind":"candidate","url":"https://cdn.example.com/{name}.mp4","content_type":"video/mp4","page_url":"https://example.com/watch","page_title":"A movie"}}"#
        )
    }

    #[test]
    fn youtube_tracking_parameters_do_not_split_video_pages() {
        let first = Url::parse("https://www.youtube.com/watch?v=video-1&t=20").unwrap();
        let second = Url::parse("https://www.youtube.com/watch?v=video-1&si=tracking").unwrap();
        let other = Url::parse("https://www.youtube.com/watch?v=video-2").unwrap();

        assert!(super::same_page(&first, &second));
        assert!(!super::same_page(&first, &other));
    }

    /// Connects, greets, and returns the live client.
    async fn connected(handle: &CaptureHandle) -> TestClient {
        let (mut client, head) = within(TestClient::connect(
            handle.address(),
            DEFAULT_PATH,
            Some(EXTENSION_ORIGIN),
        ))
        .await;

        assert!(
            head.starts_with("HTTP/1.1 101"),
            "the upgrade must be answered, got: {head}"
        );

        within(client.send(&greeting(handle.token()))).await;

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(
                r#"{"kind":"ready","version":3,"features":["browser_download","browser_session","playback_session"]}"#
            )
        );

        client
    }

    #[tokio::test]
    async fn records_a_report_and_deduplicates_it() {
        let (server, mut handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;

        within(client.send(&report("movie"))).await;

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"accepted","id":0}"#)
        );

        within(client.send(&report("movie"))).await;

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"duplicate","id":0}"#)
        );

        settle(&mut handle, |view| view.len() == 1).await;

        let view = handle.view();
        let candidate = &view.candidates()[0];

        assert_eq!(candidate.id(), 0);
        assert_eq!(candidate.seen(), 2);
        assert_eq!(candidate.content_type(), Some("video/mp4"));
        assert_eq!(candidate.path_segment(), Some("movie.mp4"));

        let origin = candidate.origin();

        let gunda_core::download::DownloadOrigin::Browser {
            page_url,
            page_title,
        } = origin
        else {
            panic!("a capture is attributed to the browser");
        };

        assert_eq!(page_url.as_str(), "https://example.com/watch");
        assert_eq!(page_title.as_deref(), Some("A movie"));
    }

    #[tokio::test]
    async fn refuses_a_report_it_cannot_download() {
        let (server, handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;

        within(client.send(
            r#"{"kind":"candidate","url":"https://cdn.example.com/segment-3.ts","content_type":"video/mp2t","page_url":"https://example.com/watch"}"#,
        ))
        .await;

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"refused","reason":"segment_stream"}"#)
        );

        assert!(handle.view().is_empty());
    }

    #[tokio::test]
    async fn answers_a_message_that_is_not_a_report() {
        let (server, handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;

        within(client.send("not json at all")).await;

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"malformed","reason":"the message was not valid protocol JSON"}"#)
        );

        // The connection survives a bad message.
        within(client.send(&report("movie"))).await;

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"accepted","id":0}"#)
        );
    }

    #[tokio::test]
    async fn records_presentations_extracted_from_a_source() {
        let (server, mut handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;
        let source = serde_json::json!({
            "kind": "source",
            "source_url": "https://www.instagram.com/api/graphql",
            "page_url": "https://www.instagram.com/reels/example/",
            "page_title": "Instagram",
            "document": {
                "media": {
                    "pk": "7",
                    "video_versions": [
                        {"url": "https://cdn.example/low.mp4", "width": 640, "height": 360},
                        {"url": "https://cdn.example/high.mp4", "width": 1080, "height": 1920}
                    ]
                }
            }
        });

        within(client.send(&source.to_string())).await;

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"recorded","accepted":[0],"duplicates":[]}"#)
        );

        settle(&mut handle, |view| view.len() == 1).await;
        let view = handle.view();
        let candidate = &view.candidates()[0];

        assert_eq!(candidate.url().as_str(), "https://cdn.example/high.mp4");
        assert_eq!(candidate.variants().len(), 2);
    }

    #[tokio::test]
    async fn requests_the_newest_capture_for_a_downloaded_page() {
        let (server, mut handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;
        within(client.send(&report("movie"))).await;
        within(client.receive()).await;

        within(client.send(r#"{"kind":"download_page","page_url":"https://example.com/watch"}"#))
            .await;

        let (candidate, format, reply) = within(async {
            loop {
                if let super::CaptureEvent::DownloadRequested {
                    candidate,
                    format,
                    reply,
                    ..
                } = handle.next_event().await.expect("the listener runs")
                {
                    break (candidate, format, reply);
                }
            }
        })
        .await;

        assert_eq!(candidate.id(), 0);
        assert_eq!(format, None);
        assert_eq!(
            candidate.url().as_str(),
            "https://cdn.example.com/movie.mp4"
        );
        reply
            .send(Ok(candidate.id()))
            .expect("the connection waits for the result");

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"download_queued","id":0}"#)
        );
    }

    #[tokio::test]
    async fn records_and_queues_a_browser_download() {
        let (server, mut handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;

        within(client.send(
            r#"{"kind":"download_browser","url":"https://cdn.example.com/report.pdf","content_type":"application/pdf","page_url":"https://example.com/files","page_title":"Files","filename":"Quarterly report.pdf","directory":"/tmp/gunda"}"#,
        ))
        .await;

        let (candidate, directory, filename, reply) = within(async {
            loop {
                if let super::CaptureEvent::DownloadRequested {
                    candidate,
                    directory,
                    filename,
                    reply,
                    ..
                } = handle.next_event().await.expect("the listener runs")
                {
                    break (candidate, directory, filename, reply);
                }
            }
        })
        .await;

        assert_eq!(candidate.id(), 0);
        assert_eq!(candidate.filename(), Some("Quarterly report.pdf"));
        assert_eq!(directory.as_deref(), Some("/tmp/gunda"));
        assert_eq!(filename.as_deref(), Some("Quarterly report.pdf"));
        reply
            .send(Ok(candidate.id()))
            .expect("the connection waits for the result");

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"download_queued","id":0}"#)
        );
    }

    #[tokio::test]
    async fn refuses_a_browser_download_it_cannot_fetch() {
        let (server, handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;

        within(client.send(
            r#"{"kind":"download_browser","url":"https://cdn.example.com/segment-3.ts","content_type":"video/mp2t","page_url":"https://example.com/watch"}"#,
        ))
        .await;

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"download_unavailable","reason":"segment_stream"}"#)
        );

        assert!(handle.view().is_empty());
    }

    #[tokio::test]
    async fn a_download_uses_the_capture_its_formats_were_listed_for() {
        let (server, mut handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;
        within(client.send(&report("movie"))).await;
        within(client.receive()).await;
        within(client.send(&report("newer"))).await;
        within(client.receive()).await;

        within(client.send(
            r#"{"kind":"download_page","page_url":"https://example.com/watch","capture_id":0}"#,
        ))
        .await;

        let (candidate, reply) = within(async {
            loop {
                if let super::CaptureEvent::DownloadRequested {
                    candidate, reply, ..
                } = handle.next_event().await.expect("the listener runs")
                {
                    break (candidate, reply);
                }
            }
        })
        .await;

        assert_eq!(candidate.id(), 0);
        assert_eq!(
            candidate.url().as_str(),
            "https://cdn.example.com/movie.mp4"
        );
        reply
            .send(Ok(candidate.id()))
            .expect("the connection waits for the result");

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"download_queued","id":0}"#)
        );
    }

    #[tokio::test]
    async fn lists_formats_for_the_newest_capture_on_a_page() {
        let (server, mut handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;
        within(client.send(&report("hls_variant/master"))).await;
        within(client.receive()).await;
        within(client.send(&report("hls_playlist/index"))).await;
        within(client.receive()).await;
        within(client.send(r#"{"kind":"list_formats","page_url":"https://example.com/watch"}"#))
            .await;

        let (candidate, reply) = within(async {
            loop {
                if let super::CaptureEvent::FormatsRequested { candidate, reply } =
                    handle.next_event().await.expect("the listener runs")
                {
                    break (candidate, reply);
                }
            }
        })
        .await;
        reply
            .send(Ok(super::FormatsResponse {
                capture_id: candidate.id(),
                formats: vec![crate::protocol::MediaFormat {
                    label: String::from("Original"),
                    group: None,
                    details: String::from("video/mp4"),
                    format: String::from("best"),
                }],
                directory: Some(String::from("/tmp")),
                filename: Some(String::from("movie.mp4")),
            }))
            .expect("the connection waits for formats");

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(
                r#"{"kind":"page_formats","capture_id":0,"formats":[{"label":"Original","details":"video/mp4","format":"best"}],"directory":"/tmp","filename":"movie.mp4"}"#
            )
        );
    }

    #[tokio::test]
    async fn a_full_listener_closes_its_idlest_connection_for_a_new_one() {
        let (server, handle) = listener().await;
        tokio::spawn(server.run());

        let mut idle = connected(&handle).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut others = Vec::new();
        for _ in 1..super::MAX_CONNECTIONS {
            others.push(connected(&handle).await);
        }

        let mut newest = connected(&handle).await;

        assert_eq!(within(idle.receive()).await, None);
        for client in others.iter_mut().chain([&mut newest]) {
            within(client.send(&report("movie"))).await;
            assert!(within(client.receive()).await.is_some());
        }
    }

    #[tokio::test]
    async fn refuses_a_page_download_without_a_capture() {
        let (server, handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;
        within(client.send(r#"{"kind":"download_page","page_url":"https://example.com/missing"}"#))
            .await;

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"download_unavailable","reason":"no_capture"}"#)
        );
    }

    #[tokio::test]
    async fn returns_download_status_through_the_capture_channel() {
        let (server, mut handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;
        within(client.send(r#"{"kind":"download_status","id":42}"#)).await;

        let reply = within(async {
            loop {
                if let super::CaptureEvent::StatusRequested { id, reply } =
                    handle.next_event().await.expect("the listener runs")
                {
                    assert_eq!(id, 42);
                    break reply;
                }
            }
        })
        .await;
        reply
            .send(Ok(crate::protocol::CaptureDownloadStatus {
                id: 42,
                name: String::from("movie.mp4"),
                state: String::from("downloading"),
                written: 10,
                total: Some(100),
                failure: None,
                source: None,
                destination: None,
                output: None,
            }))
            .expect("the connection waits for status");

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(
                r#"{"kind":"download_status","status":{"id":42,"name":"movie.mp4","state":"downloading","written":10,"total":100,"failure":null}}"#
            )
        );
    }

    #[tokio::test]
    async fn a_player_session_reaches_the_daemon_and_a_bad_one_does_not() {
        let (server, mut handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;
        within(client.send(
            r#"{"kind":"playback_session","url":"http://rr1.googlevideo.com/videoplayback","body":"AQI="}"#,
        ))
        .await;
        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"refused","reason":"unsupported_url"}"#)
        );
        within(client.send(
            r#"{"kind":"playback_session","url":"https://rr1.googlevideo.com/videoplayback","body":"AQI="}"#,
        ))
        .await;
        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"playback_session_noted"}"#)
        );

        let (url, body) = within(async {
            loop {
                if let super::CaptureEvent::PlaybackSession { url, body } =
                    handle.next_event().await.expect("the listener runs")
                {
                    break (url, body);
                }
            }
        })
        .await;
        assert_eq!(url.as_str(), "https://rr1.googlevideo.com/videoplayback");
        assert_eq!(body, [1, 2]);
    }

    #[tokio::test]
    async fn requires_the_greeting_first() {
        let (server, handle) = listener().await;
        tokio::spawn(server.run());

        let (mut client, _) = within(TestClient::connect(
            handle.address(),
            DEFAULT_PATH,
            Some(EXTENSION_ORIGIN),
        ))
        .await;

        within(client.send(&report("movie"))).await;

        assert_eq!(
            within(client.receive()).await.as_deref(),
            Some(r#"{"kind":"malformed","reason":"the first message must be a greeting"}"#)
        );

        assert_eq!(
            within(client.receive()).await,
            None,
            "the connection is closed after the refusal"
        );
    }

    #[tokio::test]
    async fn refuses_a_greeting_with_the_wrong_token() {
        let (server, handle) = listener().await;
        tokio::spawn(server.run());

        let (mut client, _) = within(TestClient::connect(
            handle.address(),
            DEFAULT_PATH,
            Some(EXTENSION_ORIGIN),
        ))
        .await;

        let other = PairingToken::generate().expect("randomness is available");
        within(client.send(&greeting(&other))).await;

        assert_eq!(
            within(client.receive()).await,
            None,
            "an unauthorized client is simply closed"
        );

        assert!(handle.view().is_empty());
    }

    #[tokio::test]
    async fn refuses_a_connection_from_a_web_page() {
        let (server, handle) = listener().await;
        tokio::spawn(server.run());

        let (mut client, _) = within(TestClient::connect(
            handle.address(),
            DEFAULT_PATH,
            Some("https://example.com"),
        ))
        .await;

        assert_eq!(within(client.receive()).await, None);

        // Even with the right token, a page origin is not served.
        let (mut client, _) = within(TestClient::connect(
            handle.address(),
            DEFAULT_PATH,
            Some("https://example.com"),
        ))
        .await;
        within(client.send(&greeting(handle.token()))).await;

        assert_eq!(within(client.receive()).await, None);
        assert!(handle.view().is_empty());
    }

    #[tokio::test]
    async fn refuses_another_request_path() {
        let (server, handle) = listener().await;
        tokio::spawn(server.run());

        let (mut client, _) = within(TestClient::connect(
            handle.address(),
            "/somewhere-else",
            None,
        ))
        .await;

        assert_eq!(within(client.receive()).await, None);
    }

    #[tokio::test]
    async fn forgets_candidates_on_request() {
        let (server, mut handle) = listener().await;
        tokio::spawn(server.run());

        let mut client = connected(&handle).await;

        within(client.send(&report("first"))).await;
        within(client.receive()).await;
        within(client.send(&report("second"))).await;
        within(client.receive()).await;

        settle(&mut handle, |view| view.len() == 2).await;

        let second = handle.view().candidates()[0].id();
        let first = handle.view().candidates()[1].id();

        within(handle.remove(first))
            .await
            .expect("the listener runs");
        settle(&mut handle, |view| view.len() == 1).await;

        assert!(handle.view().get(first).is_none());
        assert!(handle.view().get(second).is_some());

        within(handle.clear()).await.expect("the listener runs");
        settle(&mut handle, |view| view.is_empty()).await;

        assert!(handle.view().is_empty());
    }

    #[tokio::test]
    async fn stops_when_the_last_handle_is_dropped() {
        let (server, handle) = listener().await;
        let running = tokio::spawn(server.run());

        drop(handle);

        within(running).await.expect("the listener stops");
    }
}
