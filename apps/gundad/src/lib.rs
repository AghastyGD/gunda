//! The Gunda background download daemon.

mod credentials;

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::io;
use std::iter;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use gunda_capture::{
    Candidate, CandidateId, CaptureDownloadStatus, CaptureEvent, CaptureHandle, CaptureServer,
    CapturedHeader, FormatsResponse, MediaFormat, MediaVariant, PairingToken, Refusal,
    SavedCandidate, StreamFormat, endpoint_path, load_or_create_token, save_endpoint, token_path,
};
use gunda_core::application::{
    DownloadCancellation, DownloadExecutor, DownloadManager, DownloadManagerError, ExecutionInput,
    ExecutionOutput, ExecutionReport,
};
use gunda_core::download::{
    DownloadDestination, DownloadFailure, DownloadId, DownloadJob, DownloadOrigin, DownloadState,
    ExecutionSelection, FailureKind, FileConflictPolicy, NewDownload, RequestContext,
    RequestHeader, ResourceDescriptor, ResourceKind,
};
use gunda_http::{HttpClient, HttpError, HttpExecutor, title_filename, url_filename};
use gunda_ipc::{
    CaptureStatus as IpcCaptureStatus, CaptureTrackChoice, CaptureTrackView, CaptureTracks,
    CaptureView, ClientMessage, Command, Connection, JobView, NativePath, PROTOCOL_VERSION,
    QueueMove, ServerMessage, Snapshot,
};
use gunda_storage::{
    RuntimeLease, SqliteCaptureStore, SqliteDownloadRepository, SqliteQueueStore,
    SqliteSettingsStore, StoredCapture,
};
use gunda_stream::{
    FragmentedTracks, LAYOUT_BYTES, PresentationTrack, SabrFormat, StreamExecutor, TrackKind,
    TrackSize, fragmented_tracks, sabr_selection, selection_formats, session_formats,
    session_headers,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout, timeout_at};
use url::Url;

use crate::credentials::{CredentialVault, keyring_key, no_keyring};

const MAX_AUTOMATIC_ATTEMPTS: u8 = 3;
const DEFAULT_DOWNLOAD_LIMIT: u8 = 3;
const MAX_DOWNLOAD_LIMIT: u8 = 10;
const GREETING_DEADLINE: Duration = Duration::from_secs(10);
const CAPTURE_PORT: u16 = 48_123;
const MAX_PAIRED_CAPTURES: usize = 16;
const MAX_PAGE_STREAMS: usize = 8;
const MAX_KNOWN_LAYOUTS: usize = 512;
const LAYOUT_DEADLINE: Duration = Duration::from_secs(8);
// Picture and sound of one playback are requested close together.
const PAIR_WINDOW: Duration = Duration::from_secs(60);
const MIN_DURATION_TOLERANCE_MS: u64 = 1000;

// Players send a request every few seconds; only the newest per video matter.
const MAX_PLAYBACK_SESSIONS: usize = 16;

/// Failure while starting or running the daemon.
#[derive(Debug)]
pub enum DaemonError {
    Io(io::ErrorKind),
    Config(&'static str),
    Runtime,
    Ipc(gunda_ipc::IpcError),
}

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(kind) => write!(f, "daemon I/O failed: {kind:?}"),
            Self::Config(message) => f.write_str(message),
            Self::Runtime => f.write_str("daemon runtime could not start"),
            Self::Ipc(error) => write!(f, "daemon IPC failed: {error}"),
        }
    }
}

impl Error for DaemonError {}

impl From<io::Error> for DaemonError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

impl From<gunda_ipc::IpcError> for DaemonError {
    fn from(error: gunda_ipc::IpcError) -> Self {
        Self::Ipc(error)
    }
}

struct Engines {
    http: HttpExecutor,
    stream: StreamExecutor,
    probe: Arc<HttpClient>,
}

/// A picture-only capture and its sound.
struct TrackPair {
    video: Candidate,
    audio: Candidate,
    size: Option<(u32, u32)>,
}

/// A SABR request a player sent, kept as the credentials a download needs.
struct PlaybackSession {
    headers: Vec<RequestHeader>,
    formats: Vec<(i32, u64)>,
}

/// One quality of a video streamed over SABR: a picture format with the main sound.
struct SabrChoice {
    label: String,
    size: Option<u64>,
    selection: ExecutionSelection,
}

/// Adds the download's vault credentials to each attempt.
struct WithCredentials<'a, E> {
    engine: &'a E,
    headers: Vec<RequestHeader>,
}

impl<E: DownloadExecutor> DownloadExecutor for WithCredentials<'_, E> {
    type Prepared = E::Prepared;

    fn prepare(
        &self,
        mut input: ExecutionInput,
    ) -> impl Future<Output = Result<Self::Prepared, DownloadFailure>> + Send {
        if !self.headers.is_empty() {
            let mut headers = input.request.headers().to_vec();
            headers.extend(self.headers.iter().cloned());
            let mut request = RequestContext::new(input.request.url().clone(), headers);
            if let Some(selection) = input.request.selection() {
                request = request.with_selection(selection.clone());
            }
            input.request = request;
        }
        self.engine.prepare(input)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobEngine {
    Http,
    Stream,
}

/// Why a captured resource could not become a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureStartError {
    CaptureOff,
    CaptureGone,
    FormatGone,
    Unsupported,
    InvalidFolder,
    NoSession,
    NotSaved,
}

impl CaptureStartError {
    const fn refusal(self) -> Refusal {
        match self {
            Self::CaptureOff | Self::NotSaved => Refusal::CaptureUnavailable,
            Self::CaptureGone | Self::FormatGone => Refusal::NoCapture,
            Self::Unsupported => Refusal::UnsupportedMedia,
            Self::InvalidFolder => Refusal::InvalidDestination,
            Self::NoSession => Refusal::NoPlaybackSession,
        }
    }

    const fn message(self) -> &'static str {
        match self {
            Self::CaptureOff => "Browser capture is not available.",
            Self::CaptureGone => "That capture is no longer in the list.",
            Self::FormatGone => "That format is no longer available.",
            Self::Unsupported => "Gunda can't download this video.",
            Self::InvalidFolder => "The download folder is invalid.",
            Self::NoSession => "Play the video in your browser, then try again.",
            Self::NotSaved => "Could not save the new download.",
        }
    }
}

enum WorkerEvent {
    Changed,
    Notice(String),
    ClearNotice,
    Inspected {
        sequence: u64,
        id: CandidateId,
        tracks: CaptureTracks,
    },
    Finished {
        id: DownloadId,
        result: Result<ExecutionReport, DownloadManagerError>,
    },
}

/// The client connection showing each window.
///
/// A key is a download id, or `None` for the main window. A claim lasts as long
/// as the connection that made it.
#[derive(Default)]
struct WindowHosts {
    hosts: Mutex<HashMap<Option<i64>, mpsc::UnboundedSender<()>>>,
}

impl WindowHosts {
    fn hosts(&self) -> MutexGuard<'_, HashMap<Option<i64>, mpsc::UnboundedSender<()>>> {
        self.hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Claims a window, or asks its current host to bring it forward.
    fn claim(&self, key: Option<i64>, host: &mpsc::UnboundedSender<()>) -> bool {
        let mut hosts = self.hosts();
        if let Some(current) = hosts.get(&key)
            && !current.same_channel(host)
            && current.send(()).is_ok()
        {
            return false;
        }
        hosts.insert(key, host.clone());
        true
    }

    fn release(&self, key: Option<i64>, host: &mpsc::UnboundedSender<()>) {
        let mut hosts = self.hosts();
        if hosts
            .get(&key)
            .is_some_and(|current| current.same_channel(host))
        {
            hosts.remove(&key);
        }
    }
}

struct CommandRequest {
    command: Command,
    response: oneshot::Sender<Result<(), String>>,
}

struct CreateInput {
    url: String,
    directory: NativePath,
    preferred_filename: Option<String>,
    selection: Option<String>,
    page_url: Option<String>,
    page_title: Option<String>,
    engine: Option<String>,
}

struct Daemon {
    manager: Arc<DownloadManager<SqliteDownloadRepository>>,
    engines: Arc<Engines>,
    credentials: Arc<CredentialVault>,
    active_jobs: BTreeMap<DownloadId, DownloadCancellation>,
    pending_outputs: BTreeMap<DownloadId, ExecutionOutput>,
    worker_tx: mpsc::UnboundedSender<WorkerEvent>,
    capture: Option<CaptureHandle>,
    capture_problem: Option<String>,
    capture_tracks: Option<CaptureTracks>,
    capture_store: SqliteCaptureStore,
    queue_store: SqliteQueueStore,
    settings_store: SqliteSettingsStore,
    // A download created after the last load is behind every known one.
    queue: HashMap<DownloadId, i64>,
    download_limit: u8,
    // How many reports each stored capture had when written.
    stored_captures: HashMap<CandidateId, u32>,
    // `None` records a file that is not one fragmented track.
    layouts: HashMap<Url, Option<FragmentedTracks>>,
    last_download_directory: Option<PathBuf>,
    inspection_sequence: u64,
    notice: Option<String>,
    playback_sessions: VecDeque<PlaybackSession>,
}

impl Daemon {
    async fn handle_command(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::Create {
                url,
                directory,
                preferred_filename,
                selection,
                page_url,
                page_title,
                engine,
            } => {
                self.create(CreateInput {
                    url,
                    directory,
                    preferred_filename,
                    selection,
                    page_url,
                    page_title,
                    engine,
                })
                .await
            }
            Command::Pause { id } => self.pause(download_id(id)?).await,
            Command::Resume { id } => self.resume(download_id(id)?).await,
            Command::Retry { id } => self.retry(download_id(id)?).await,
            Command::Restart { id } => self.restart(download_id(id)?).await,
            Command::Cancel { id } => self.cancel(download_id(id)?).await,
            Command::MoveInQueue { id, to } => self.move_in_queue(download_id(id)?, to).await,
            Command::SetDownloadLimit { limit } => self.set_download_limit(limit).await,
            Command::SaveStatus { id } => self.save_status(download_id(id)?).await,
            Command::InspectCapture { id } => self.inspect_capture(id),
            Command::DownloadCapture {
                id,
                directory,
                track,
            } => self
                .download_capture(id, directory, track)
                .await
                .map(|_| ())
                .map_err(|error| error.message().to_owned()),
            Command::DismissCapture { id } => self.dismiss_capture(id).await,
            Command::ClearCaptures => self.clear_captures().await,
            Command::HostWindow { .. } => {
                Err("Windows are claimed by the client connection.".into())
            }
        }
    }

    async fn create(&mut self, input: CreateInput) -> Result<(), String> {
        let CreateInput {
            url,
            directory,
            preferred_filename,
            selection,
            page_url,
            page_title,
            engine,
        } = input;
        let url = validate_url(&url)?;
        let directory = directory
            .to_path()
            .map_err(|_| "Invalid destination folder.")?;
        let selection = selection
            .map(ExecutionSelection::new)
            .transpose()
            .map_err(|_| "Invalid stream selection.")?;
        let origin = match page_url {
            Some(page_url) => DownloadOrigin::Browser {
                page_url: validate_url(&page_url)?,
                page_title,
            },
            None => DownloadOrigin::Desktop,
        };
        let expected_kind = match engine.as_deref() {
            Some("stream") => Some(url_stream_kind(&url).unwrap_or(ResourceKind::Hls)),
            Some("http") => Some(ResourceKind::File),
            None => None,
            Some(_) => return Err("Unknown download engine.".into()),
        };
        let mut request = RequestContext::new(url, Vec::new());
        if let Some(selection) = selection {
            request = request.with_selection(selection);
        }
        if let Some(kind) = expected_kind {
            request = request.with_expected_kind(kind);
        }

        self.manager
            .create(NewDownload::new(
                request,
                DownloadDestination::new(directory, preferred_filename, FileConflictPolicy::Rename),
                origin,
            ))
            .await
            .map_err(|_| "Could not save the new download.")?;
        Ok(())
    }

    async fn pause(&mut self, id: DownloadId) -> Result<(), String> {
        if let Some(control) = self.active_jobs.get(&id).cloned() {
            return if control.request_pause() {
                Ok(())
            } else {
                Err("This download cannot be paused.".into())
            };
        }

        self.manager
            .pause(id)
            .await
            .map(|_| ())
            .map_err(|_| "This download cannot be paused.".into())
    }

    async fn resume(&mut self, id: DownloadId) -> Result<(), String> {
        if self.active_jobs.contains_key(&id) {
            return Err("This download is already running.".into());
        }

        let engine = self.engine_of(id);
        let available = match self.manager.job(id) {
            Some(job) => match engine {
                JobEngine::Http => self.engines.http.can_resume(&job).await,
                JobEngine::Stream => self.engines.stream.can_resume(&job).await,
            },
            None => return Err("This download does not exist.".into()),
        }
        .map_err(|_| "Could not check saved progress.".to_string())?;

        if !available {
            return Err("This download must start over.".into());
        }

        self.manager
            .resume(id)
            .await
            .map(|_| ())
            .map_err(|_| "This download cannot be resumed.".to_string())?;
        Ok(())
    }

    async fn retry(&mut self, id: DownloadId) -> Result<(), String> {
        if self.active_jobs.contains_key(&id) {
            return Err("This download is already running.".into());
        }

        self.manager
            .retry(id)
            .await
            .map(|_| ())
            .map_err(|_| "This download cannot be retried.".to_string())?;
        Ok(())
    }

    async fn restart(&mut self, id: DownloadId) -> Result<(), String> {
        if self.active_jobs.contains_key(&id) {
            return Err("This download is still running.".into());
        }

        let engine = self.engine_of(id);
        let directory = self
            .manager
            .job(id)
            .filter(|job| job.state().can_restart())
            .map(|job| job.destination().directory().to_path_buf())
            .ok_or_else(|| "This download cannot be restarted.".to_string())?;

        let reset = match engine {
            JobEngine::Http => self
                .engines
                .http
                .reset_for_restart(id, &directory)
                .await
                .is_err(),
            JobEngine::Stream => self
                .engines
                .stream
                .reset_for_restart(id, &directory)
                .await
                .is_err(),
        };
        if reset {
            return Err("The previous download data could not be cleared.".into());
        }

        self.manager
            .restart(id)
            .await
            .map(|_| ())
            .map_err(|_| "This download could not be restarted.".to_string())?;
        Ok(())
    }

    async fn cancel(&mut self, id: DownloadId) -> Result<(), String> {
        if let Some(control) = self.active_jobs.get(&id).cloned() {
            control.request();
            return Ok(());
        }

        self.manager
            .cancel(id)
            .await
            .map_err(|_| "This download cannot be cancelled.".to_string())?;
        self.credentials.forget(id).await;
        Ok(())
    }

    async fn save_status(&mut self, id: DownloadId) -> Result<(), String> {
        let output = self
            .pending_outputs
            .get(&id)
            .ok_or_else(|| "There is no saved file status to update.".to_string())?;

        self.manager
            .confirm_published_output(id, output)
            .await
            .map_err(|_| "The file is saved, but its status could not be updated.".to_string())?;
        self.pending_outputs.remove(&id);
        Ok(())
    }

    fn inspect_capture(&mut self, id: CandidateId) -> Result<(), String> {
        let captured = self
            .captured(id)
            .map_err(|error| error.message().to_owned())?;
        self.inspection_sequence = self.inspection_sequence.saturating_add(1);
        let sequence = self.inspection_sequence;
        self.capture_tracks = None;

        if !captured.formats.is_empty() {
            self.capture_tracks = Some(CaptureTracks {
                id,
                tracks: sabr_choices(&captured.formats)
                    .into_iter()
                    .map(|choice| CaptureTrackView {
                        details: sabr_details(choice.size),
                        label: choice.label,
                        group: None,
                        size_bytes: choice.size,
                        url: captured.url.as_str().to_owned(),
                        filename: None,
                        selection: Some(choice.selection.as_str().to_owned()),
                    })
                    .collect(),
                problem: None,
            });
            return Ok(());
        }

        if !captured.variants.is_empty() {
            self.capture_tracks = Some(CaptureTracks {
                id,
                tracks: captured.variants.iter().map(capture_variant_view).collect(),
                problem: None,
            });
            return Ok(());
        }

        let engines = Arc::clone(&self.engines);
        let updates = self.worker_tx.clone();

        tokio::spawn(async move {
            let request = RequestContext::new(captured.url, captured.headers);
            let tracks = match engines.stream.inspect(&request).await {
                Ok(presentation) => presentation
                    .tracks()
                    .iter()
                    .map(capture_track_view)
                    .collect(),
                Err(_) => {
                    let _ = updates.send(WorkerEvent::Inspected {
                        sequence,
                        id,
                        tracks: CaptureTracks {
                            id,
                            tracks: Vec::new(),
                            problem: Some("Could not read the available qualities.".into()),
                        },
                    });
                    return;
                }
            };

            let _ = updates.send(WorkerEvent::Inspected {
                sequence,
                id,
                tracks: CaptureTracks {
                    id,
                    tracks,
                    problem: None,
                },
            });
        });
        Ok(())
    }

    async fn download_capture(
        &mut self,
        id: CandidateId,
        directory: NativePath,
        track: Option<CaptureTrackChoice>,
    ) -> Result<DownloadId, CaptureStartError> {
        if track.is_none()
            && let Ok(candidate) = self.capture_candidate(id)
            && let Some(pair) = self
                .pairs(&candidate)
                .await
                .into_iter()
                .find(|pair| pair.video.id() == id || pair.audio.id() == id)
        {
            return self.download_pair(pair, directory, None).await;
        }

        let captured = self.captured(id)?;
        let directory = directory
            .to_path()
            .map_err(|_| CaptureStartError::InvalidFolder)?;
        let remembered_directory = directory.clone();
        let (url, track_filename, selection) = match track {
            Some(track) => {
                let url = validate_url(&track.url).map_err(|_| CaptureStartError::Unsupported)?;
                let selection = track
                    .selection
                    .map(ExecutionSelection::new)
                    .transpose()
                    .map_err(|_| CaptureStartError::FormatGone)?;
                (url, track.filename, selection)
            }
            None => (captured.url.clone(), None, None),
        };
        let streamed = !captured.formats.is_empty();
        let selection = match selection {
            None if streamed => sabr_choices(&captured.formats)
                .into_iter()
                .next()
                .map(|choice| choice.selection),
            selection => selection,
        };
        let extension = capture_extension(&captured, track_filename.as_deref());
        let filename = track_filename.clone().or_else(|| {
            preferred_capture_filename(
                captured.filename.as_deref(),
                captured.page_title.as_deref(),
                extension.as_deref(),
            )
        });
        // Sensitive headers go to the vault, never into the job record.
        let (credentials, public) = if streamed {
            let session = self
                .session_for(&captured.formats)
                .ok_or(CaptureStartError::NoSession)?;
            let public = captured
                .headers
                .into_iter()
                .filter(|header| !header.is_sensitive())
                .collect();
            (session, public)
        } else if url.origin() == captured.url.origin() {
            captured
                .headers
                .into_iter()
                .partition(RequestHeader::is_sensitive)
        } else {
            (Vec::new(), Vec::new())
        };
        let mut request = RequestContext::new(url, public).with_expected_kind(captured.kind);
        if let Some(selection) = selection {
            request = request.with_selection(selection);
        }

        let id = self
            .manager
            .create(NewDownload::new(
                request,
                DownloadDestination::new(directory, filename, FileConflictPolicy::Rename),
                captured.origin,
            ))
            .await
            .map_err(|_| CaptureStartError::NotSaved)?
            .download_id();

        self.credentials.keep(id, credentials).await;
        self.last_download_directory = Some(remembered_directory);
        self.capture_tracks = None;
        self.inspection_sequence = self.inspection_sequence.saturating_add(1);
        Ok(id)
    }

    // The extension shows these failures in its own window.
    async fn download_requested(
        &mut self,
        candidate: &Candidate,
        format: Option<&str>,
        directory: Option<String>,
        filename: Option<String>,
    ) -> Result<u64, CaptureStartError> {
        let directory = directory
            .filter(|directory| !directory.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| self.last_download_directory.clone())
            .or_else(default_download_directory)
            .ok_or(CaptureStartError::InvalidFolder)?;
        let directory =
            NativePath::from_path(&directory).map_err(|_| CaptureStartError::InvalidFolder)?;
        let sibling;
        let (candidate, format) = match format.and_then(|format| format.strip_prefix("capture:")) {
            Some(rest) => {
                let (id, format) = rest.split_once(':').ok_or(CaptureStartError::FormatGone)?;
                let id = id.parse().map_err(|_| CaptureStartError::FormatGone)?;
                sibling = self
                    .capture_candidate(id)
                    .map_err(|_| CaptureStartError::FormatGone)?;
                if sibling.page_url() != candidate.page_url() || !page_stream(&sibling) {
                    return Err(CaptureStartError::FormatGone);
                }
                (&sibling, Some(format))
            }
            None => (candidate, format),
        };
        if let Some(ids) = format.and_then(|format| format.strip_prefix("tracks:")) {
            let id = self
                .download_tracks(candidate, ids, directory, filename)
                .await?;
            return download_id_value(id).ok_or(CaptureStartError::NotSaved);
        }
        let choice = capture_choice(candidate, format, filename)?;
        let selected_url = choice
            .as_ref()
            .and_then(|choice| Url::parse(&choice.url).ok())
            .unwrap_or_else(|| candidate.url().clone());
        let selected = choice
            .as_ref()
            .and_then(|choice| choice.selection.as_deref());
        let already_active = self.manager.jobs().into_iter().find_map(|job| {
            (job.request().url() == &selected_url
                && job.request().selection().map(ExecutionSelection::as_str) == selected
                && matches!(
                    job.state(),
                    DownloadState::Queued | DownloadState::Downloading
                ))
            .then(|| download_id_value(job.id()))
            .flatten()
        });
        if let Some(id) = already_active {
            return Ok(id);
        }

        let id = self
            .download_capture(candidate.id(), directory, choice)
            .await?;
        download_id_value(id).ok_or(CaptureStartError::NotSaved)
    }

    async fn dismiss_capture(&mut self, id: CandidateId) -> Result<(), String> {
        self.capture_handle()?
            .remove(id)
            .await
            .map_err(|_| "The video could not be removed from the list.".to_string())?;
        if self
            .capture_tracks
            .as_ref()
            .is_some_and(|tracks| tracks.id == id)
        {
            self.capture_tracks = None;
        }
        self.inspection_sequence = self.inspection_sequence.saturating_add(1);
        Ok(())
    }

    async fn clear_captures(&mut self) -> Result<(), String> {
        self.capture_handle()?
            .clear()
            .await
            .map_err(|_| "The capture list could not be cleared.".to_string())?;
        self.capture_tracks = None;
        self.inspection_sequence = self.inspection_sequence.saturating_add(1);
        Ok(())
    }

    fn capture_handle(&self) -> Result<&CaptureHandle, String> {
        self.capture
            .as_ref()
            .ok_or_else(|| "Browser capture is not available.".to_string())
    }

    fn capture_candidate(&self, id: CandidateId) -> Result<Candidate, String> {
        self.capture_handle()?
            .view()
            .get(id)
            .cloned()
            .ok_or_else(|| "That video is no longer in the list.".to_string())
    }

    /// The picture-only captures on a candidate's page, each with its sound.
    async fn pairs(&mut self, candidate: &Candidate) -> Vec<TrackPair> {
        if !single_file(candidate) {
            return Vec::new();
        }
        let Ok(capture) = self.capture_handle() else {
            return Vec::new();
        };
        let mut siblings: Vec<Candidate> = capture
            .view()
            .candidates()
            .iter()
            .filter(|other| {
                other.id() != candidate.id()
                    && other.page_url() == candidate.page_url()
                    && single_file(other)
            })
            .take(MAX_PAIRED_CAPTURES - 1)
            .cloned()
            .collect();
        // A lone file has nothing to pair with, so its origin is not asked.
        if siblings.is_empty() {
            return Vec::new();
        }
        siblings.push(candidate.clone());

        let layouts = self.layouts_of(&siblings).await;
        let single = layouts
            .iter()
            .any(|(other, tracks)| other.id() == candidate.id() && tracks.is_single_track());
        if !single {
            return Vec::new();
        }
        let (videos, audios): (Vec<_>, Vec<_>) = layouts
            .into_iter()
            .filter(|(_, tracks)| tracks.is_single_track())
            .partition(|(_, tracks)| tracks.has_video());
        let mut pairs: Vec<TrackPair> = videos
            .into_iter()
            .filter_map(|(video, tracks)| {
                let audio = partner(&video, &tracks, &audios)?.clone();
                Some(TrackPair {
                    video,
                    audio,
                    size: tracks.video_size(),
                })
            })
            .collect();
        pairs.sort_by_key(|pair| Reverse(pair.size.map(|(width, height)| width.min(height))));
        pairs
    }

    /// The fragmented layout of each candidate that has one.
    ///
    /// Unknown files are read together under one deadline. An unreachable
    /// origin is asked again next time; a readable file is not.
    async fn layouts_of(&mut self, candidates: &[Candidate]) -> Vec<(Candidate, FragmentedTracks)> {
        let mut probes = JoinSet::new();
        for candidate in candidates {
            if self.layouts.contains_key(candidate.url()) {
                continue;
            }
            let client = Arc::clone(&self.engines.probe);
            let request = RequestContext::new(
                candidate.url().clone(),
                candidate.request_headers().to_vec(),
            );
            probes.spawn(async move {
                let tracks = read_layout(&client, &request).await;
                (request.url().clone(), tracks)
            });
        }
        let deadline = Instant::now() + LAYOUT_DEADLINE;
        while let Ok(Some(probe)) = timeout_at(deadline, probes.join_next()).await {
            let Ok((url, Ok(tracks))) = probe else {
                continue;
            };
            if self.layouts.len() >= MAX_KNOWN_LAYOUTS {
                self.layouts.clear();
            }
            self.layouts.insert(url, tracks);
        }

        candidates
            .iter()
            .filter_map(|candidate| {
                let tracks = (*self.layouts.get(candidate.url())?)?;
                Some((candidate.clone(), tracks))
            })
            .collect()
    }

    async fn download_tracks(
        &mut self,
        candidate: &Candidate,
        ids: &str,
        directory: NativePath,
        filename: Option<String>,
    ) -> Result<DownloadId, CaptureStartError> {
        let (video, audio) = ids
            .split_once(':')
            .and_then(|(video, audio)| Some((video.parse().ok()?, audio.parse().ok()?)))
            .ok_or(CaptureStartError::FormatGone)?;
        let pair = TrackPair {
            video: self
                .capture_candidate(video)
                .map_err(|_| CaptureStartError::FormatGone)?,
            audio: self
                .capture_candidate(audio)
                .map_err(|_| CaptureStartError::FormatGone)?,
            size: None,
        };
        let same_page =
            |other: &Candidate| other.page_url() == candidate.page_url() && single_file(other);
        if !same_page(&pair.video) || !same_page(&pair.audio) {
            return Err(CaptureStartError::FormatGone);
        }

        self.download_pair(pair, directory, filename).await
    }

    async fn download_pair(
        &mut self,
        pair: TrackPair,
        directory: NativePath,
        filename: Option<String>,
    ) -> Result<DownloadId, CaptureStartError> {
        let active = self.manager.jobs().into_iter().find(|job| {
            job.request().url() == pair.video.url()
                && job.request().companion() == Some(pair.audio.url())
                && matches!(
                    job.state(),
                    DownloadState::Queued | DownloadState::Downloading
                )
        });
        if let Some(job) = active {
            return Ok(job.id());
        }
        let directory = directory
            .to_path()
            .map_err(|_| CaptureStartError::InvalidFolder)?;
        let filename = filename.or_else(|| {
            preferred_capture_filename(pair.video.filename(), pair.video.page_title(), Some("mp4"))
        });
        // Sensitive headers go to the vault, never into the job record.
        let (credentials, public): (Vec<RequestHeader>, Vec<RequestHeader>) = pair
            .video
            .request_headers()
            .iter()
            .cloned()
            .partition(RequestHeader::is_sensitive);
        let request = RequestContext::new(pair.video.url().clone(), public)
            .with_companion(pair.audio.url().clone());

        let id = self
            .manager
            .create(NewDownload::new(
                request,
                DownloadDestination::new(directory.clone(), filename, FileConflictPolicy::Rename),
                pair.video.origin(),
            ))
            .await
            .map_err(|_| CaptureStartError::NotSaved)?
            .download_id();

        self.credentials.keep(id, credentials).await;
        self.last_download_directory = Some(directory);
        self.capture_tracks = None;
        self.inspection_sequence = self.inspection_sequence.saturating_add(1);
        Ok(id)
    }

    fn captured(&self, id: CandidateId) -> Result<Captured, CaptureStartError> {
        let candidate = self
            .capture
            .as_ref()
            .ok_or(CaptureStartError::CaptureOff)?
            .view()
            .get(id)
            .cloned()
            .ok_or(CaptureStartError::CaptureGone)?;
        if candidate.kind() == ResourceKind::Unknown && candidate.stream_formats().is_empty() {
            return Err(CaptureStartError::Unsupported);
        }

        Ok(Captured {
            url: candidate.url().clone(),
            origin: candidate.origin(),
            kind: candidate.kind(),
            content_type: candidate.content_type().map(str::to_owned),
            page_title: candidate.page_title().map(str::to_owned),
            filename: candidate.filename().map(str::to_owned),
            variants: candidate.variants().to_vec(),
            formats: candidate.stream_formats().to_vec(),
            headers: candidate.request_headers().to_vec(),
        })
    }

    /// The newest player session for a video with these formats.
    fn session_for(&self, formats: &[StreamFormat]) -> Option<Vec<RequestHeader>> {
        self.playback_sessions
            .iter()
            .find(|session| {
                formats.iter().any(|format| {
                    session
                        .formats
                        .contains(&(format.itag(), format.last_modified()))
                })
            })
            .map(|session| session.headers.clone())
    }

    async fn note_playback_session(&mut self, url: &Url, body: &[u8]) {
        let Some(headers) = session_headers(url, body) else {
            return;
        };
        let formats = session_formats(body);
        if formats.is_empty() {
            return;
        }

        // A download stopped by an ended session continues with the new one.
        for job in self.manager.jobs() {
            if self.active_jobs.contains_key(&job.id()) || job.state().is_terminal() {
                continue;
            }
            let Some((video, audio)) = job.request().selection().and_then(selection_formats) else {
                continue;
            };
            if [video, audio]
                .iter()
                .any(|format| formats.contains(&(format.itag, format.last_modified)))
            {
                self.credentials.keep(job.id(), headers.clone()).await;
            }
        }

        self.playback_sessions
            .push_front(PlaybackSession { headers, formats });
        self.playback_sessions.truncate(MAX_PLAYBACK_SESSIONS);
    }

    fn engine_of(&self, id: DownloadId) -> JobEngine {
        self.manager
            .job(id)
            .map_or(JobEngine::Http, |job| job_engine(&job))
    }

    /// Waiting downloads in the order they start.
    fn waiting(&self) -> Vec<(DownloadId, i64)> {
        let mut waiting: Vec<_> = self
            .manager
            .jobs()
            .into_iter()
            .filter(|job| {
                job.state() == DownloadState::Queued && !self.active_jobs.contains_key(&job.id())
            })
            .map(|job| {
                let id = job.id();
                (id, self.queue.get(&id).copied().unwrap_or(i64::MAX))
            })
            .collect();
        waiting.sort_unstable_by_key(|(id, position)| (*position, *id));
        waiting
    }

    async fn move_in_queue(&mut self, id: DownloadId, to: QueueMove) -> Result<(), String> {
        let positions = self
            .queue_store
            .positions()
            .await
            .map_err(|_| "Could not change the queue.".to_string())?;
        let last = positions.iter().map(|(_, position)| *position).max();
        self.queue = positions.into_iter().collect();

        let changes = queue_move(&self.waiting(), last.unwrap_or(0), id, to)
            .ok_or_else(|| "Only waiting downloads can be moved.".to_string())?;
        if changes.is_empty() {
            return Ok(());
        }
        self.queue_store
            .set_positions(&changes)
            .await
            .map_err(|_| "Could not change the queue.".to_string())?;
        self.queue.extend(changes);
        Ok(())
    }

    async fn set_download_limit(&mut self, limit: u8) -> Result<(), String> {
        if !(1..=MAX_DOWNLOAD_LIMIT).contains(&limit) {
            return Err(format!(
                "Choose between 1 and {MAX_DOWNLOAD_LIMIT} downloads at a time."
            ));
        }
        self.settings_store
            .set_max_concurrent_downloads(limit)
            .await
            .map_err(|_| "Could not save the setting.".to_string())?;
        self.download_limit = limit;
        Ok(())
    }

    fn schedule_jobs(&mut self) {
        let waiting = self.waiting();
        let free = usize::from(self.download_limit).saturating_sub(self.active_jobs.len());
        for (id, _) in waiting.into_iter().take(free) {
            let Some(job) = self.manager.job(id) else {
                continue;
            };
            let engine = job_engine(&job);
            let cancellation = DownloadCancellation::new();
            self.active_jobs.insert(id, cancellation.clone());

            let manager = Arc::clone(&self.manager);
            let engines = Arc::clone(&self.engines);
            let credentials = Arc::clone(&self.credentials);
            let updates = self.worker_tx.clone();
            tokio::spawn(async move {
                let headers = credentials.headers(id).await;
                let result = match engine {
                    JobEngine::Http => {
                        let engine = WithCredentials {
                            engine: &engines.http,
                            headers,
                        };
                        execute_job(&manager, &engine, id, cancellation, &updates).await
                    }
                    JobEngine::Stream => {
                        let engine = WithCredentials {
                            engine: &engines.stream,
                            headers,
                        };
                        execute_job(&manager, &engine, id, cancellation, &updates).await
                    }
                };
                let _ = updates.send(WorkerEvent::Finished { id, result });
            });
        }
    }

    async fn handle_worker_event(&mut self, event: Option<WorkerEvent>) {
        let Some(event) = event else {
            return;
        };

        match event {
            WorkerEvent::Notice(message) => self.notice = Some(message),
            WorkerEvent::ClearNotice => self.notice = None,
            WorkerEvent::Changed => {}
            WorkerEvent::Inspected {
                sequence,
                id,
                tracks,
            } => {
                let candidate_exists = self
                    .capture
                    .as_ref()
                    .is_some_and(|capture| capture.view().get(id).is_some());
                if sequence == self.inspection_sequence && candidate_exists {
                    self.capture_tracks = Some(tracks);
                }
            }
            WorkerEvent::Finished { id, result } => {
                self.active_jobs.remove(&id);
                if self
                    .manager
                    .job(id)
                    .is_none_or(|job| job.state().is_terminal())
                {
                    self.credentials.forget(id).await;
                }
                match result {
                    Err(DownloadManagerError::CompletionNotPersisted {
                        destination,
                        written_bytes,
                        cleanup_pending,
                        ..
                    }) => {
                        self.pending_outputs.insert(
                            id,
                            ExecutionOutput {
                                destination,
                                written_bytes,
                                cleanup_pending,
                            },
                        );
                        self.notice = Some("The file was saved.".into());
                    }
                    Err(_) => {
                        self.notice =
                            Some("The download could not be completed. Check its details.".into())
                    }
                    Ok(_) => {}
                }
                self.schedule_jobs();
            }
        }
    }

    async fn snapshot(&self) -> Result<Snapshot, gunda_ipc::IpcError> {
        let places: HashMap<DownloadId, u32> = self
            .waiting()
            .into_iter()
            .zip(1..)
            .map(|((id, _), place)| (id, place))
            .collect();
        let mut jobs = Vec::new();

        for job in self.manager.jobs() {
            let place = places.get(&job.id()).copied();
            jobs.push(self.job_view(&job, place).await?);
        }

        Ok(Snapshot {
            jobs,
            active: self.active_jobs.keys().map(|id| id.value()).collect(),
            captures: self
                .capture
                .as_ref()
                .map(|capture| {
                    capture
                        .view()
                        .candidates()
                        .iter()
                        .map(capture_view)
                        .collect()
                })
                .unwrap_or_default(),
            capture_tracks: self.capture_tracks.clone(),
            capture: self.capture.as_ref().map(|capture| IpcCaptureStatus {
                endpoint: capture.endpoint(),
                token: capture.token().as_str().to_owned(),
            }),
            capture_problem: self.capture_problem.clone(),
            notice: self.notice.clone(),
            download_limit: self.download_limit,
        })
    }

    async fn job_view(
        &self,
        job: &DownloadJob,
        queue_position: Option<u32>,
    ) -> Result<JobView, gunda_ipc::IpcError> {
        let id = job.id();
        let active = self.active_jobs.get(&id);
        let resume_available = if active.is_some() {
            false
        } else {
            match self.engine_of(id) {
                JobEngine::Http => self.engines.http.can_resume(job).await,
                JobEngine::Stream => self.engines.stream.can_resume(job).await,
            }
            .unwrap_or(false)
        };
        let failure = job.last_failure();

        Ok(JobView {
            id: id.value(),
            name: job_name(job),
            state: state_name(job.state()).to_owned(),
            written: job.progress().downloaded_bytes(),
            total: job.progress().total_bytes(),
            source: job.request().url().origin().ascii_serialization(),
            origin: match job.origin() {
                DownloadOrigin::Desktop => "Desktop",
                DownloadOrigin::Browser { .. } => "Browser",
                DownloadOrigin::Cli => "CLI",
            }
            .into(),
            destination: NativePath::from_path(job.destination().directory())?,
            output: job
                .resolved_destination()
                .filter(|_| job.state() == DownloadState::Completed)
                .map(|destination| NativePath::from_path(destination.final_path()))
                .transpose()?,
            failure_kind: failure.map(|failure| failure_kind_name(failure.kind()).to_owned()),
            failure_message: failure.map(|failure| failure.message().to_owned()),
            retryable: failure.is_some_and(DownloadFailure::is_retryable),
            resume_available,
            pause_supported: active.is_some_and(DownloadCancellation::pause_supported),
            completion_pending: self.pending_outputs.contains_key(&id),
            queue_position,
        })
    }
}

/// Where captured credentials are kept between runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKeyring {
    System,
    /// Memory only, for tests.
    Disabled,
}

/// Runs the daemon until the process receives an interrupt.
pub async fn run(directory: PathBuf) -> Result<(), DaemonError> {
    run_with(directory, CredentialKeyring::System).await
}

pub async fn run_with(directory: PathBuf, keyring: CredentialKeyring) -> Result<(), DaemonError> {
    std::fs::create_dir_all(&directory)?;
    let _lease = RuntimeLease::acquire(directory.join("gunda.runtime.lock"))
        .map_err(|_| DaemonError::Config("Another Gunda process is using this data directory."))?;
    let repository = SqliteDownloadRepository::open(directory.join("gunda.sqlite3"))
        .await
        .map_err(|_| DaemonError::Config("Could not open saved downloads."))?;
    let http_store = repository.http_resume_store();
    let stream_store = repository.stream_resume_store();
    let capture_store = repository.capture_store();
    let queue_store = repository.queue_store();
    let settings_store = repository.settings_store();
    let queue = queue_store
        .positions()
        .await
        .map_err(|_| DaemonError::Config("Could not load saved downloads."))?
        .into_iter()
        .collect();
    let download_limit = settings_store
        .max_concurrent_downloads()
        .await
        .map_err(|_| DaemonError::Config("Could not load settings."))?
        .filter(|limit| (1..=MAX_DOWNLOAD_LIMIT).contains(limit))
        .unwrap_or(DEFAULT_DOWNLOAD_LIMIT);
    let credentials = Arc::new(CredentialVault::new(
        repository.credential_store(),
        match keyring {
            CredentialKeyring::System => keyring_key,
            CredentialKeyring::Disabled => no_keyring,
        },
    ));
    let (saved_captures, stored_captures) = load_captures(&capture_store, &credentials).await;
    let manager = Arc::new(
        DownloadManager::start(repository)
            .await
            .map_err(|_| DaemonError::Config("Could not load saved downloads."))?,
    );
    credentials
        .retain(|id| {
            manager
                .job(id)
                .is_some_and(|job| !job.state().is_terminal())
        })
        .await;
    let engines = Arc::new(Engines {
        http: HttpExecutor::with_resume_store(
            HttpClient::new().map_err(|_| DaemonError::Runtime)?,
            http_store,
        ),
        stream: StreamExecutor::with_resume_store(
            HttpClient::new().map_err(|_| DaemonError::Runtime)?,
            stream_store,
        ),
        probe: Arc::new(HttpClient::new().map_err(|_| DaemonError::Runtime)?),
    });
    let (capture, capture_problem) = start_capture(&directory, saved_captures).await;
    let token = load_or_create_token(&directory.join("gundad-token"))
        .map_err(|_| DaemonError::Config("Could not load the daemon token."))?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    gunda_ipc::write_endpoint(&directory, &format!("127.0.0.1:{}", address.port()))?;

    let (snapshot_tx, snapshot_rx) = watch::channel(Snapshot::default());
    let (command_tx, mut command_rx) = mpsc::channel(32);
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    tokio::spawn(accept_clients(
        listener,
        token,
        command_tx,
        snapshot_rx,
        Arc::new(WindowHosts::default()),
    ));

    let mut daemon = Daemon {
        manager,
        engines,
        credentials,
        active_jobs: BTreeMap::new(),
        pending_outputs: BTreeMap::new(),
        worker_tx,
        capture,
        capture_problem,
        capture_tracks: None,
        capture_store,
        queue_store,
        settings_store,
        queue,
        download_limit,
        stored_captures,
        layouts: HashMap::new(),
        last_download_directory: None,
        inspection_sequence: 0,
        notice: None,
        playback_sessions: VecDeque::new(),
    };
    daemon.store_captures().await;
    publish_snapshot(&daemon, &snapshot_tx).await?;

    loop {
        tokio::select! {
            request = command_rx.recv() => {
                let Some(request) = request else {
                    break;
                };
                let result = daemon.handle_command(request.command).await;
                let _ = request.response.send(result);
                daemon.schedule_jobs();
                publish_snapshot(&daemon, &snapshot_tx).await?;
            }
            event = worker_rx.recv() => {
                daemon.handle_worker_event(event).await;
                publish_snapshot(&daemon, &snapshot_tx).await?;
            }
            event = capture_event(&mut daemon.capture) => {
                daemon.handle_capture_event(event).await;
                daemon.schedule_jobs();
                publish_snapshot(&daemon, &snapshot_tx).await?;
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }

    Ok(())
}

// Every loaded id starts as unwritten, so the first store rewrites what was
// restored and deletes what was not.
async fn load_captures(
    store: &SqliteCaptureStore,
    credentials: &CredentialVault,
) -> (Vec<SavedCandidate>, HashMap<CandidateId, u32>) {
    let Ok(stored) = store.all().await else {
        return (Vec::new(), HashMap::new());
    };
    let ids = stored.iter().map(|capture| (capture.id, 0)).collect();
    let mut saved = Vec::with_capacity(stored.len());
    for capture in stored {
        let headers = match &capture.credentials {
            Some(sealed) => credentials.open_capture(capture.id, sealed).await,
            None => Vec::new(),
        };
        saved.push(SavedCandidate {
            id: capture.id,
            record: capture.record,
            headers: headers
                .iter()
                .map(|header| CapturedHeader {
                    name: header.name().to_owned(),
                    value: header.value().to_owned(),
                })
                .collect(),
        });
    }
    (saved, ids)
}

async fn start_capture(
    directory: &Path,
    saved: Vec<SavedCandidate>,
) -> (Option<CaptureHandle>, Option<String>) {
    let token = match load_or_create_token(&token_path(directory)) {
        Ok(token) => token,
        Err(_) => {
            return (None, Some("Browser capture could not start.".into()));
        }
    };

    let preferred = CaptureServer::bind_to(
        SocketAddr::from((Ipv4Addr::LOCALHOST, CAPTURE_PORT)),
        token.clone(),
    )
    .await;
    let bound = match preferred {
        Ok(bound) => Ok(bound),
        Err(_) => CaptureServer::bind(token).await,
    };

    match bound {
        Ok((mut server, handle)) => {
            server.restore(saved);
            if save_endpoint(&endpoint_path(directory), &handle.endpoint()).is_err() {
                return (
                    None,
                    Some("The browser capture endpoint could not be published.".into()),
                );
            }
            tokio::spawn(server.run());
            (Some(handle), None)
        }
        Err(_) => (None, Some("Browser capture could not start.".into())),
    }
}

async fn capture_event(
    capture: &mut Option<CaptureHandle>,
) -> Result<CaptureEvent, gunda_capture::CaptureError> {
    match capture {
        Some(handle) => handle.next_event().await,
        None => std::future::pending().await,
    }
}

impl Daemon {
    async fn handle_capture_event(
        &mut self,
        event: Result<CaptureEvent, gunda_capture::CaptureError>,
    ) {
        match event {
            Ok(CaptureEvent::Changed) => self.store_captures().await,
            Ok(CaptureEvent::FormatsRequested { candidate, reply }) => {
                let formats = self.formats_for_candidate(&candidate).await;
                let _ = reply.send(formats);
            }
            Ok(CaptureEvent::DownloadRequested {
                candidate,
                format,
                directory,
                filename,
                reply,
            }) => {
                let result = self
                    .download_requested(&candidate, format.as_deref(), directory, filename)
                    .await
                    .map_err(CaptureStartError::refusal);
                let _ = reply.send(result);
            }
            Ok(CaptureEvent::PlaybackSession { url, body }) => {
                self.note_playback_session(&url, &body).await;
            }
            Ok(CaptureEvent::StatusRequested { id, reply }) => {
                let status = i64::try_from(id)
                    .ok()
                    .and_then(|id| DownloadId::new(id).ok())
                    .and_then(|id| self.manager.job(id))
                    .and_then(|job| {
                        Some(CaptureDownloadStatus {
                            id: download_id_value(job.id())?,
                            name: job_name(&job),
                            state: state_name(job.state()).to_owned(),
                            written: job.progress().downloaded_bytes(),
                            total: job.progress().total_bytes(),
                            failure: job
                                .last_failure()
                                .map(|failure| failure_kind_name(failure.kind()).to_owned()),
                            source: Some(job.request().url().origin().ascii_serialization()),
                            destination: Some(
                                job.destination().directory().to_string_lossy().into_owned(),
                            ),
                            output: job
                                .resolved_destination()
                                .filter(|_| job.state() == DownloadState::Completed)
                                .map(|destination| {
                                    destination.final_path().to_string_lossy().into_owned()
                                }),
                        })
                    })
                    .ok_or(Refusal::NoDownload);
                let _ = reply.send(status);
            }
            Err(_) => self.handle_capture_change(false),
        }
    }

    async fn formats_for_candidate(
        &mut self,
        candidate: &Candidate,
    ) -> Result<FormatsResponse, Refusal> {
        let pairs = self.pairs(candidate).await;
        let formats = if !candidate.stream_formats().is_empty() {
            sabr_choices(candidate.stream_formats())
                .into_iter()
                .map(|choice| MediaFormat {
                    details: sabr_details(choice.size),
                    label: choice.label,
                    group: None,
                    format: format!("selection:{}", choice.selection.as_str()),
                })
                .collect()
        } else if !pairs.is_empty() {
            pairs
                .iter()
                .map(|pair| MediaFormat {
                    label: pair.size.map_or_else(
                        || String::from("Video"),
                        |(width, height)| format!("{}p", width.min(height)),
                    ),
                    group: None,
                    details: String::from("Video and audio"),
                    format: format!("tracks:{}:{}", pair.video.id(), pair.audio.id()),
                })
                .collect()
        } else if candidate.kind() == ResourceKind::File && !candidate.variants().is_empty() {
            candidate
                .variants()
                .iter()
                .enumerate()
                .map(|(index, variant)| {
                    let view = capture_variant_view(variant);
                    MediaFormat {
                        label: view.label,
                        group: view.group,
                        details: view.details,
                        format: format!("variant:{index}"),
                    }
                })
                .collect()
        } else if page_stream(candidate) {
            self.page_stream_formats(candidate).await?
        } else {
            let mut details = capture_type_name(candidate).to_owned();
            if let Some(bytes) = candidate.size_bytes().or_else(|| {
                candidate
                    .variants()
                    .iter()
                    .filter_map(MediaVariant::size)
                    .max()
            }) {
                details.push_str(" · ");
                details.push_str(&format_size(bytes));
            }
            vec![MediaFormat {
                label: candidate
                    .filename()
                    .or_else(|| candidate.page_title())
                    .unwrap_or("Original file")
                    .to_owned(),
                group: None,
                details,
                format: String::from("best"),
            }]
        };

        if formats.is_empty() {
            Err(Refusal::CaptureUnavailable)
        } else {
            let extension = suggested_capture_extension(candidate);

            Ok(FormatsResponse {
                capture_id: candidate.id(),
                formats,
                directory: self
                    .last_download_directory
                    .clone()
                    .or_else(default_download_directory)
                    .and_then(|directory| directory.to_str().map(str::to_owned)),
                filename: preferred_capture_filename(
                    candidate.filename(),
                    candidate.page_title(),
                    Some(&extension),
                ),
            })
        }
    }

    // Players that switch quality load a separate playlist for each one.
    async fn page_stream_formats(
        &self,
        candidate: &Candidate,
    ) -> Result<Vec<MediaFormat>, Refusal> {
        let siblings: Vec<Candidate> = self.capture.as_ref().map_or_else(Vec::new, |capture| {
            capture
                .view()
                .candidates()
                .iter()
                .filter(|other| {
                    other.id() != candidate.id()
                        && other.page_url() == candidate.page_url()
                        && page_stream(other)
                })
                .take(MAX_PAGE_STREAMS - 1)
                .cloned()
                .collect()
        });

        let mut formats = Vec::new();
        let mut urls = HashSet::new();
        let mut labels = HashSet::new();
        let mut merged = false;
        for (position, source) in iter::once(candidate).chain(&siblings).enumerate() {
            let sibling = position > 0;
            let request =
                RequestContext::new(source.url().clone(), source.request_headers().to_vec());
            let presentation = match self.engines.stream.inspect(&request).await {
                Ok(presentation) => presentation,
                // An older playlist may have expired while the chosen one still plays.
                Err(_) if sibling => continue,
                Err(_) => return Err(Refusal::CaptureUnavailable),
            };
            for (index, track) in presentation.tracks().iter().enumerate() {
                // A media playlist names no quality of its own.
                if sibling && track.kind() == TrackKind::Video && track.resolution().is_none() {
                    continue;
                }
                let label = (
                    track_kind_name(track.kind()),
                    track.label().to_owned(),
                    track.group().map(str::to_owned),
                );
                if !urls.insert(track.url().clone()) || !labels.insert(label) {
                    continue;
                }
                let size = declared_track_size(source, track);
                let mut details = vec![track_kind_name(track.kind()).to_owned()];
                if let Some(bytes) = size.or_else(|| track.size().bytes()) {
                    details.push(format_size(bytes));
                }
                let format = track.selection().map_or_else(
                    || format!("track:{index}"),
                    |selection| {
                        format!(
                            "selection:{}",
                            selection_with_size(selection.as_str(), size)
                        )
                    },
                );
                merged |= sibling;
                formats.push((
                    track.resolution(),
                    MediaFormat {
                        label: track.label().to_owned(),
                        group: track.group().map(str::to_owned),
                        details: details.join(" · "),
                        format: if sibling {
                            format!("capture:{}:{format}", source.id())
                        } else {
                            format
                        },
                    },
                ));
            }
        }

        if merged {
            formats.sort_by_key(|(resolution, _)| {
                Reverse(resolution.map(|(width, height)| width.min(height)))
            });
        }
        Ok(formats.into_iter().map(|(_, format)| format).collect())
    }

    async fn store_captures(&mut self) {
        let Some(capture) = &self.capture else {
            return;
        };
        let view = capture.view();
        let current: HashSet<CandidateId> = view.candidates().iter().map(Candidate::id).collect();
        let gone: Vec<CandidateId> = self
            .stored_captures
            .keys()
            .copied()
            .filter(|id| !current.contains(id))
            .collect();
        for id in gone {
            if self.capture_store.delete(id).await.is_ok() {
                self.stored_captures.remove(&id);
            }
        }

        for candidate in view.candidates() {
            let id = candidate.id();
            if self.stored_captures.get(&id) == Some(&candidate.seen()) {
                continue;
            }
            let capture = StoredCapture {
                id,
                record: candidate.saved_record(),
                credentials: self
                    .credentials
                    .seal_capture(id, candidate.request_headers())
                    .await,
            };
            if self.capture_store.save(&capture).await.is_ok() {
                self.stored_captures.insert(id, candidate.seen());
            }
        }
    }

    fn handle_capture_change(&mut self, running: bool) {
        if running {
            return;
        }

        self.capture = None;
        self.capture_problem = Some("Browser capture stopped.".into());
        self.capture_tracks = None;
        self.inspection_sequence = self.inspection_sequence.saturating_add(1);
    }
}

fn default_download_directory() -> Option<PathBuf> {
    directories::UserDirs::new()
        .and_then(|directories| directories.download_dir().map(Path::to_path_buf))
}

async fn publish_snapshot(
    daemon: &Daemon,
    sender: &watch::Sender<Snapshot>,
) -> Result<(), gunda_ipc::IpcError> {
    sender.send_replace(daemon.snapshot().await?);
    Ok(())
}

async fn accept_clients(
    listener: TcpListener,
    token: PairingToken,
    commands: mpsc::Sender<CommandRequest>,
    snapshots: watch::Receiver<Snapshot>,
    windows: Arc<WindowHosts>,
) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let token = token.clone();
        let commands = commands.clone();
        let snapshots = snapshots.clone();
        let windows = Arc::clone(&windows);
        tokio::spawn(async move {
            let (focus, focused) = mpsc::unbounded_channel();
            let mut hosted = None;
            let _ = serve_client(
                stream,
                token,
                commands,
                snapshots,
                ClientWindow {
                    windows: &windows,
                    focus: &focus,
                    focused,
                    hosted: &mut hosted,
                },
            )
            .await;
            if let Some(key) = hosted {
                windows.release(key, &focus);
            }
        });
    }
}

/// The window state of one client connection.
struct ClientWindow<'a> {
    windows: &'a WindowHosts,
    focus: &'a mpsc::UnboundedSender<()>,
    focused: mpsc::UnboundedReceiver<()>,
    hosted: &'a mut Option<Option<i64>>,
}

async fn serve_client(
    stream: TcpStream,
    token: PairingToken,
    commands: mpsc::Sender<CommandRequest>,
    mut snapshots: watch::Receiver<Snapshot>,
    mut window: ClientWindow<'_>,
) -> Result<(), gunda_ipc::IpcError> {
    let mut connection = Connection::from_stream(stream);
    let hello = timeout(GREETING_DEADLINE, connection.receive::<ClientMessage>())
        .await
        .map_err(|_| gunda_ipc::IpcError::InvalidMessage)??;

    match hello {
        ClientMessage::Hello {
            version,
            token: presented,
        } if version == PROTOCOL_VERSION && token.matches(&presented) => {}
        _ => {
            let _ = connection
                .send(&ServerMessage::Error {
                    message: "Unauthorized daemon client.".into(),
                })
                .await;
            return Err(gunda_ipc::IpcError::Unauthorized);
        }
    }

    let (mut reader, mut writer) = connection.into_parts();
    let snapshot = Box::new(snapshots.borrow().clone());
    writer.send(&ServerMessage::Snapshot { snapshot }).await?;

    loop {
        tokio::select! {
            message = reader.receive::<ClientMessage>() => {
                match message? {
                    ClientMessage::Command {
                        command: Command::HostWindow { download },
                    } => {
                        if let Some(previous) = window.hosted.take() {
                            window.windows.release(previous, window.focus);
                        }
                        let accepted = window.windows.claim(download, window.focus);
                        if accepted {
                            *window.hosted = Some(download);
                        }
                        writer.send(&ServerMessage::WindowHosted { accepted }).await?;
                    }
                    ClientMessage::Command { command } => {
                        let (response, result) = oneshot::channel();
                        if commands.send(CommandRequest { command, response }).await.is_err() {
                            return Ok(());
                        }
                        if let Ok(Err(message)) = result.await {
                            writer.send(&ServerMessage::Error { message }).await?;
                        }
                    }
                    ClientMessage::Hello { .. } => {
                        writer
                            .send(&ServerMessage::Error {
                                message: "The daemon connection was already authenticated.".into(),
                            })
                            .await?;
                    }
                }
            }
            Some(()) = window.focused.recv() => {
                if let Some(download) = *window.hosted {
                    writer.send(&ServerMessage::ShowWindow { download }).await?;
                }
            }
            changed = snapshots.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                let snapshot = Box::new(snapshots.borrow().clone());
                writer.send(&ServerMessage::Snapshot { snapshot }).await?;
            }
        }
    }
}

async fn execute_job<E: DownloadExecutor>(
    manager: &DownloadManager<SqliteDownloadRepository>,
    executor: &E,
    id: DownloadId,
    cancellation: DownloadCancellation,
    updates: &mpsc::UnboundedSender<WorkerEvent>,
) -> Result<ExecutionReport, DownloadManagerError> {
    let control = cancellation.clone();
    let mut attempts = 0;

    loop {
        attempts += 1;
        let result = manager
            .execute_controlled_with_updates(id, executor, cancellation.clone(), |_, _| {
                let _ = updates.send(WorkerEvent::Changed);
            })
            .await;

        let retryable = matches!(
            &result,
            Ok(report)
                if matches!(
                    &report.event,
                    gunda_core::application::DownloadEvent::Failed { failure, .. }
                        if failure.is_retryable()
                )
        );
        if !retryable || attempts >= MAX_AUTOMATIC_ATTEMPTS {
            return result;
        }

        manager.retry(id).await?;
        let delay_seconds = 1_u64 << (attempts - 1);
        let _ = updates.send(WorkerEvent::Notice(format!(
            "Connection problem. Trying again in {delay_seconds} seconds…"
        )));

        tokio::select! {
            _ = control.stopped() => {}
            _ = tokio::time::sleep(Duration::from_secs(delay_seconds)) => {}
        }
        let _ = updates.send(WorkerEvent::ClearNotice);
    }
}

struct Captured {
    url: Url,
    origin: DownloadOrigin,
    kind: ResourceKind,
    content_type: Option<String>,
    page_title: Option<String>,
    filename: Option<String>,
    variants: Vec<MediaVariant>,
    formats: Vec<StreamFormat>,
    headers: Vec<RequestHeader>,
}

fn filename_extension(filename: &str) -> Option<String> {
    Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_owned)
}

fn preferred_capture_filename(
    filename: Option<&str>,
    page_title: Option<&str>,
    extension: Option<&str>,
) -> Option<String> {
    filename
        .and_then(|filename| title_filename(filename, None))
        .map(|filename| {
            if Path::new(&filename).extension().is_some() {
                filename
            } else if let Some(extension) = extension {
                format!("{filename}.{extension}")
            } else {
                filename
            }
        })
        .or_else(|| page_title.and_then(|title| title_filename(title, extension)))
        .or_else(|| extension.map(|extension| format!("download.{extension}")))
}

fn capture_extension(captured: &Captured, track_filename: Option<&str>) -> Option<String> {
    track_filename
        .and_then(filename_extension)
        .or_else(|| captured.filename.as_deref().and_then(filename_extension))
        .or_else(|| {
            captured
                .content_type
                .as_deref()
                .and_then(content_type_extension)
                .map(str::to_owned)
        })
        .or_else(|| match captured.kind {
            ResourceKind::Hls | ResourceKind::Dash => Some("mp4".into()),
            ResourceKind::File | ResourceKind::Unknown => {
                url_filename(&captured.url).and_then(|filename| filename_extension(&filename))
            }
        })
}

fn content_type_extension(content_type: &str) -> Option<&'static str> {
    match content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "video/mp4" => Some("mp4"),
        "video/webm" => Some("webm"),
        "video/quicktime" => Some("mov"),
        "video/x-flv" | "video/flv" => Some("flv"),
        "video/x-msvideo" | "video/avi" => Some("avi"),
        "video/x-ms-wmv" | "video/wmv" => Some("wmv"),
        "video/mpeg" => Some("mpg"),
        "video/3gpp" => Some("3gp"),
        "video/ogg" => Some("ogv"),
        "audio/mp4" | "audio/x-m4a" => Some("m4a"),
        "audio/mpeg" => Some("mp3"),
        "audio/aac" => Some("aac"),
        "audio/ogg" => Some("ogg"),
        "audio/opus" => Some("opus"),
        "audio/flac" => Some("flac"),
        "audio/wav" | "audio/x-wav" => Some("wav"),
        "application/pdf" => Some("pdf"),
        "application/zip" | "application/x-zip-compressed" => Some("zip"),
        "application/x-7z-compressed" => Some("7z"),
        "application/x-rar-compressed" | "application/vnd.rar" => Some("rar"),
        "application/gzip" | "application/x-gzip" => Some("gz"),
        "application/x-tar" => Some("tar"),
        "application/msword" => Some("doc"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.ms-excel" => Some("xls"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "application/vnd.ms-powerpoint" => Some("ppt"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => Some("pptx"),
        "application/epub+zip" => Some("epub"),
        "application/vnd.android.package-archive" => Some("apk"),
        "application/x-iso9660-image" => Some("iso"),
        "text/plain" => Some("txt"),
        "text/csv" => Some("csv"),
        "application/json" => Some("json"),
        "application/xml" | "text/xml" => Some("xml"),
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/svg+xml" => Some("svg"),
        _ => None,
    }
}

/// The positions that carry out one move, or `None` when `id` is not waiting.
///
/// `waiting` is in start order and `last` is the highest stored position.
fn queue_move(
    waiting: &[(DownloadId, i64)],
    last: i64,
    id: DownloadId,
    to: QueueMove,
) -> Option<Vec<(DownloadId, i64)>> {
    let index = waiting.iter().position(|(waiting, _)| *waiting == id)?;
    let (_, position) = waiting[index];
    let swap = |other: usize| {
        let (neighbour, neighbour_position) = waiting[other];
        vec![(id, neighbour_position), (neighbour, position)]
    };
    let first = index == 0;
    let last_waiting = index + 1 == waiting.len();

    Some(match to {
        QueueMove::Top | QueueMove::Up if first => Vec::new(),
        QueueMove::Down | QueueMove::Bottom if last_waiting => Vec::new(),
        QueueMove::Top => vec![(id, waiting[0].1.saturating_sub(1))],
        QueueMove::Up => swap(index - 1),
        QueueMove::Down => swap(index + 1),
        QueueMove::Bottom => vec![(id, last.saturating_add(1))],
    })
}

/// The qualities a SABR video can be saved in, best first.
///
/// Each MP4 picture height is offered once, in AVC when it exists since more
/// players read it than AV1, with the original sound at its best bitrate.
fn sabr_choices(formats: &[StreamFormat]) -> Vec<SabrChoice> {
    let codec = |format: &StreamFormat, prefix: &str| {
        format
            .codecs()
            .is_some_and(|codecs| codecs.starts_with(prefix))
    };
    let Some(audio) = formats
        .iter()
        .filter(|format| !format.is_video() && codec(format, "mp4a"))
        .max_by_key(|format| {
            (
                format.is_main_audio(),
                format.xtags().is_none(),
                format.bitrate(),
            )
        })
    else {
        return Vec::new();
    };
    let short_side = |format: &StreamFormat| {
        format
            .resolution()
            .map_or(0, |(width, height)| width.min(height))
    };
    let mut videos: Vec<&StreamFormat> = formats
        .iter()
        .filter(|format| format.is_video() && (codec(format, "avc1") || codec(format, "av01")))
        .collect();
    videos.sort_by_key(|format| {
        (
            Reverse(short_side(format)),
            !codec(format, "avc1"),
            Reverse(format.bitrate()),
        )
    });
    videos.dedup_by_key(|format| short_side(format));

    videos
        .into_iter()
        .filter_map(|video| {
            let selection = sabr_selection(&sabr_format(video), &sabr_format(audio))?;
            Some(SabrChoice {
                label: video
                    .label()
                    .map_or_else(|| format!("{}p", short_side(video)), str::to_owned),
                size: video
                    .size()
                    .zip(audio.size())
                    .and_then(|(video, audio)| video.checked_add(audio)),
                selection,
            })
        })
        .collect()
}

fn sabr_format(format: &StreamFormat) -> SabrFormat {
    SabrFormat {
        itag: format.itag(),
        last_modified: format.last_modified(),
        xtags: format.xtags().map(str::to_owned),
        length: format.size(),
    }
}

fn sabr_details(size: Option<u64>) -> String {
    match size {
        Some(bytes) => format!("Video and audio · {}", format_size(bytes)),
        None => String::from("Video and audio"),
    }
}

/// A plain captured file, as opposed to a stream or a page's quality list.
fn single_file(candidate: &Candidate) -> bool {
    candidate.kind() == ResourceKind::File && candidate.variants().is_empty()
}

fn page_stream(candidate: &Candidate) -> bool {
    matches!(candidate.kind(), ResourceKind::Hls | ResourceKind::Dash)
        && candidate.stream_formats().is_empty()
}

async fn read_layout(
    client: &HttpClient,
    request: &RequestContext,
) -> Result<Option<FragmentedTracks>, HttpError> {
    let mut body = client.open(request).await?;
    let mut head = Vec::new();
    while head.len() < LAYOUT_BYTES {
        let Some(chunk) = body.next_chunk().await? else {
            break;
        };
        head.extend_from_slice(&chunk);
    }
    head.truncate(LAYOUT_BYTES);

    Ok(fragmented_tracks(&head))
}

/// The sound capture that belongs with a picture capture.
///
/// Equal durations decide when both files declare one; otherwise the sound
/// fetched nearest in time, within [`PAIR_WINDOW`], is taken.
fn partner<'a>(
    video: &Candidate,
    tracks: &FragmentedTracks,
    audios: &'a [(Candidate, FragmentedTracks)],
) -> Option<&'a Candidate> {
    let apart = |audio: &Candidate| time_between(video.first_seen(), audio.first_seen());

    if let Some(duration) = tracks.duration_millis() {
        let tolerance = (duration / 50).max(MIN_DURATION_TOLERANCE_MS);
        let matched = audios
            .iter()
            .filter_map(|(audio, sound)| {
                let difference = sound.duration_millis()?.abs_diff(duration);
                (difference <= tolerance).then_some((audio, difference))
            })
            .min_by_key(|(audio, difference)| (*difference, apart(audio)));
        if let Some((audio, _)) = matched {
            return Some(audio);
        }
    }

    audios
        .iter()
        .filter(|(audio, sound)| {
            (tracks.duration_millis().is_none() || sound.duration_millis().is_none())
                && apart(audio) <= PAIR_WINDOW
        })
        .min_by_key(|(audio, _)| apart(audio))
        .map(|(audio, _)| audio)
}

fn time_between(first: SystemTime, second: SystemTime) -> Duration {
    first
        .duration_since(second)
        .unwrap_or_else(|later| later.duration())
}

fn capture_view(candidate: &Candidate) -> CaptureView {
    CaptureView {
        id: candidate.id(),
        url: candidate.url().as_str().to_owned(),
        kind: capture_kind_name(candidate.kind()).to_owned(),
        content_type: candidate.content_type().map(str::to_owned),
        page_title: candidate.page_title().map(str::to_owned),
        filename: candidate.filename().map(str::to_owned),
        size_bytes: if matches!(candidate.kind(), ResourceKind::Hls | ResourceKind::Dash) {
            None
        } else {
            candidate.size_bytes().or_else(|| {
                candidate
                    .variants()
                    .iter()
                    .filter_map(MediaVariant::size)
                    .max()
            })
        },
        seen: candidate.seen(),
        segmented: matches!(candidate.kind(), ResourceKind::Hls | ResourceKind::Dash),
        selectable: matches!(candidate.kind(), ResourceKind::Hls | ResourceKind::Dash)
            || candidate.variants().len() > 1,
    }
}

fn capture_variant_view(variant: &MediaVariant) -> CaptureTrackView {
    let mut details = vec![String::from("Video")];
    if let Some(bytes) = variant.size() {
        details.push(format_size(bytes));
    }

    CaptureTrackView {
        label: variant.label(),
        group: None,
        details: details.join(" · "),
        size_bytes: variant.size(),
        url: variant.url().as_str().to_owned(),
        filename: None,
        selection: None,
    }
}

fn capture_choice(
    candidate: &Candidate,
    format: Option<&str>,
    filename: Option<String>,
) -> Result<Option<CaptureTrackChoice>, CaptureStartError> {
    let Some(format) = format.filter(|format| !format.is_empty() && *format != "best") else {
        return Ok(filename.map(|filename| CaptureTrackChoice {
            url: candidate.url().as_str().to_owned(),
            filename: Some(filename),
            selection: None,
        }));
    };

    if let Some(index) = format.strip_prefix("variant:") {
        let index = index
            .parse::<usize>()
            .map_err(|_| CaptureStartError::FormatGone)?;
        let variant = candidate
            .variants()
            .get(index)
            .ok_or(CaptureStartError::FormatGone)?;

        return Ok(Some(CaptureTrackChoice {
            url: variant.url().as_str().to_owned(),
            filename,
            selection: None,
        }));
    }

    if let Some(selection) = format.strip_prefix("selection:") {
        return Ok(Some(CaptureTrackChoice {
            url: candidate.url().as_str().to_owned(),
            filename,
            selection: Some(selection.to_owned()),
        }));
    }

    if format.starts_with("track:") {
        return Ok(filename.map(|filename| CaptureTrackChoice {
            url: candidate.url().as_str().to_owned(),
            filename: Some(filename),
            selection: None,
        }));
    }

    Err(CaptureStartError::FormatGone)
}

fn suggested_capture_extension(candidate: &Candidate) -> String {
    if matches!(candidate.kind(), ResourceKind::Hls | ResourceKind::Dash) {
        return String::from("mp4");
    }
    candidate
        .filename()
        .and_then(filename_extension)
        .or_else(|| {
            candidate
                .content_type()
                .and_then(content_type_extension)
                .map(str::to_owned)
        })
        .or_else(|| {
            url_filename(candidate.url()).and_then(|filename| filename_extension(&filename))
        })
        .unwrap_or_else(|| String::from("bin"))
}

fn declared_track_size(candidate: &Candidate, track: &PresentationTrack) -> Option<u64> {
    if let TrackSize::Exact(bytes) = track.size() {
        return Some(bytes);
    }
    declared_size(
        candidate.variants(),
        track.kind(),
        track.resolution(),
        track.bandwidth(),
        track.codecs(),
    )
}

/// Sizes a stream track from the formats the page listed for the same media.
///
/// Sites list one resolution in several codecs of different sizes, so only
/// formats in the codecs the track declares count. Several matches are told
/// apart by bitrate; when that is impossible no size is claimed.
fn declared_size(
    variants: &[MediaVariant],
    kind: TrackKind,
    resolution: Option<(u32, u32)>,
    bandwidth: Option<u64>,
    codecs: Option<&str>,
) -> Option<u64> {
    let families = codecs.map(codec_families).unwrap_or_default();
    let matches_codecs = |variant: &&MediaVariant| {
        families.is_empty()
            || variant.codecs().is_some_and(|codecs| {
                codec_families(codecs)
                    .iter()
                    .all(|family| families.contains(family))
            })
    };
    let declares_audio =
        families.is_empty() || families.iter().any(|family| is_audio_codec(family));
    let audio = || {
        variants
            .iter()
            .filter(|variant| variant.resolution().is_none() && variant.size().is_some())
            .filter(matches_codecs)
            .filter_map(MediaVariant::size)
            .max()
    };

    match kind {
        TrackKind::Video => {
            let video = variants
                .iter()
                .filter(|variant| {
                    variant.resolution().is_some()
                        && variant.resolution() == resolution
                        && variant.size().is_some()
                })
                .filter(matches_codecs)
                .collect::<Vec<_>>();
            let video = match video.as_slice() {
                [] => return None,
                [only] => only.size()?,
                several => {
                    let bandwidth = bandwidth?;
                    several
                        .iter()
                        .filter_map(|variant| Some((variant.bitrate()?, variant.size()?)))
                        .min_by_key(|(bitrate, _)| bitrate.abs_diff(bandwidth))
                        .map(|(_, size)| size)?
                }
            };
            let audio = if declares_audio { audio() } else { None };
            Some(video.saturating_add(audio.unwrap_or_default()))
        }
        TrackKind::Audio => audio(),
        TrackKind::Text | TrackKind::Unknown => None,
    }
}

/// Reduces codec strings such as `avc1.4d401f,mp4a.40.2` to codec families.
fn codec_families(codecs: &str) -> Vec<&'static str> {
    codecs
        .split(',')
        .filter_map(|codec| {
            let family = codec.trim().split('.').next()?.to_ascii_lowercase();
            Some(match family.as_str() {
                "avc1" | "avc3" => "avc",
                "hvc1" | "hev1" => "hevc",
                "vp09" | "vp9" => "vp9",
                "vp08" | "vp8" => "vp8",
                "av01" => "av1",
                "mp4a" => "aac",
                "opus" => "opus",
                "vorbis" => "vorbis",
                "ac-3" => "ac-3",
                "ec-3" => "ec-3",
                "flac" => "flac",
                _ => "other",
            })
        })
        .collect()
}

fn is_audio_codec(family: &str) -> bool {
    matches!(family, "aac" | "opus" | "vorbis" | "ac-3" | "ec-3" | "flac")
}

fn selection_with_size(selection: &str, size: Option<u64>) -> String {
    // Only HLS selectors carry an optional declared total; a DASH selector
    // rejects any part it does not define.
    if !selection.starts_with("hls:") {
        return selection.to_owned();
    }

    size.map_or_else(
        || selection.to_owned(),
        |size| format!("{selection}:{size}"),
    )
}

fn capture_track_view(track: &PresentationTrack) -> CaptureTrackView {
    CaptureTrackView {
        label: track.label().to_owned(),
        group: track.group().map(str::to_owned),
        details: format!(
            "{} · {}",
            track_kind_name(track.kind()),
            size_hint(track.size())
        ),
        size_bytes: track.size().bytes(),
        url: track.url().as_str().to_owned(),
        filename: track.filename().map(str::to_owned),
        selection: track
            .selection()
            .map(ExecutionSelection::as_str)
            .map(str::to_owned),
    }
}

fn capture_kind_name(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::Hls => "HLS",
        ResourceKind::Dash => "DASH",
        ResourceKind::File => "File",
        ResourceKind::Unknown => "Unknown",
    }
}

/// What the user is looking at, without exposing MIME types in the window.
fn capture_type_name(candidate: &Candidate) -> &'static str {
    if matches!(candidate.kind(), ResourceKind::Hls | ResourceKind::Dash) {
        return "Stream";
    }
    match candidate.content_type() {
        Some(content_type) if content_type.starts_with("video/") => "Video",
        Some(content_type) if content_type.starts_with("audio/") => "Audio",
        _ => "File",
    }
}

fn track_kind_name(kind: TrackKind) -> &'static str {
    match kind {
        TrackKind::Video => "Video",
        TrackKind::Audio => "Audio",
        TrackKind::Text => "Subtitles",
        TrackKind::Unknown => "Media",
    }
}

fn size_hint(size: TrackSize) -> String {
    match size {
        TrackSize::Exact(total) => format_size(total),
        TrackSize::Estimated(total) => format!("~{}", format_size(total)),
        TrackSize::Unknown => "Size unknown".to_owned(),
    }
}

fn format_size(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];

    let mut amount = value as f64;
    let mut unit = 0;
    while amount >= 1024.0 && unit < UNITS.len() - 1 {
        amount /= 1024.0;
        unit += 1;
    }

    if unit == 0 {
        format!("{value} B")
    } else {
        format!("{amount:.1} {}", UNITS[unit])
    }
}

fn download_id(id: i64) -> Result<DownloadId, String> {
    DownloadId::new(id).map_err(|_| "Invalid download identifier.".into())
}

fn validate_url(value: &str) -> Result<Url, String> {
    let url = Url::parse(value.trim()).map_err(|_| "Enter a valid URL.".to_string())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("Use an HTTP or HTTPS URL.".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URLs containing a username or password are not supported.".into());
    }
    Ok(url)
}

// Two files muxed into one, and SABR sessions, only run in the stream engine.
// Otherwise inspection records the actual kind, which a restart clears again.
fn job_engine(job: &DownloadJob) -> JobEngine {
    if job.request().companion().is_some()
        || job
            .request()
            .selection()
            .and_then(selection_formats)
            .is_some()
    {
        return JobEngine::Stream;
    }
    let kind = job
        .resource()
        .map(ResourceDescriptor::kind)
        .or_else(|| job.request().expected_kind())
        .or_else(|| url_stream_kind(job.request().url()));

    match kind {
        Some(ResourceKind::Hls | ResourceKind::Dash) => JobEngine::Stream,
        _ => JobEngine::Http,
    }
}

fn url_stream_kind(url: &Url) -> Option<ResourceKind> {
    let path = url.path().to_ascii_lowercase();
    if path.ends_with(".m3u8") {
        Some(ResourceKind::Hls)
    } else if path.ends_with(".mpd") {
        Some(ResourceKind::Dash)
    } else {
        None
    }
}

fn job_name(job: &DownloadJob) -> String {
    job.resolved_destination()
        .and_then(|destination| destination.final_path().file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .or_else(|| job.destination().preferred_filename().map(str::to_owned))
        .unwrap_or_else(|| {
            if matches!(
                job.state(),
                DownloadState::Queued | DownloadState::Inspecting
            ) {
                "Preparing download…".into()
            } else {
                "Unnamed file".into()
            }
        })
}

fn state_name(state: DownloadState) -> &'static str {
    match state {
        DownloadState::Queued => "queued",
        DownloadState::Inspecting => "inspecting",
        DownloadState::Downloading => "downloading",
        DownloadState::Paused => "paused",
        DownloadState::Finalizing => "finalizing",
        DownloadState::Completed => "completed",
        DownloadState::Failed => "failed",
        DownloadState::Cancelled => "cancelled",
        DownloadState::Interrupted => "interrupted",
    }
}

fn download_id_value(id: DownloadId) -> Option<u64> {
    u64::try_from(id.value()).ok()
}

fn failure_kind_name(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::Network => "network",
        FailureKind::Authentication => "authentication",
        FailureKind::RemoteRejected => "remote_rejected",
        FailureKind::InvalidResponse => "invalid_response",
        FailureKind::UnsupportedResource => "unsupported_resource",
        FailureKind::PermissionDenied => "permission_denied",
        FailureKind::DiskFull => "disk_full",
        FailureKind::Integrity => "integrity",
        FailureKind::Storage => "storage",
        FailureKind::Internal => "internal",
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gunda_capture::{MediaVariant, Refusal, StreamFormat, extract};
    use gunda_core::download::{
        DownloadDestination, DownloadId, DownloadJob, DownloadOrigin, DownloadState,
        FileConflictPolicy, NewDownload, RequestContext, ResourceDescriptor, ResourceKind,
    };
    use gunda_ipc::QueueMove;
    use gunda_stream::{TrackKind, selection_formats};
    use serde_json::json;
    use time::OffsetDateTime;
    use tokio::sync::mpsc;
    use url::Url;

    use super::{
        CaptureStartError, JobEngine, WindowHosts, content_type_extension, declared_size,
        filename_extension, job_engine, preferred_capture_filename, queue_move, sabr_choices,
    };

    /// A Short streamed over SABR, in two codecs at 1080p and with a second mix of its sound.
    fn streamed_formats() -> Vec<StreamFormat> {
        let video = |itag: u32, codecs: &str, short: u32, size: u64| {
            json!({
                "itag": itag,
                "mimeType": format!("video/mp4; codecs=\"{codecs}\""),
                "width": short,
                "height": short * 16 / 9,
                "lastModified": format!("17000000000{itag:05}"),
                "contentLength": size.to_string(),
                "qualityLabel": format!("{short}p"),
            })
        };
        let document = json!({
            "videoDetails": { "videoId": "mz4XhvHKaAE" },
            "streamingData": {
                "serverAbrStreamingUrl": "https://rr1---sn-a.googlevideo.com/videoplayback",
                "adaptiveFormats": [
                    video(399, "av01.0.08M.08", 1080, 1_500),
                    video(137, "avc1.640028", 1080, 2_000),
                    video(136, "avc1.4d401f", 720, 1_000),
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "lastModified": "1700000000000140",
                        "xtags": "CggKA2RyYxIBMQ",
                        "isDrc": true,
                        "bitrate": 140_000,
                        "contentLength": "310"
                    },
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "lastModified": "1700000000000140",
                        "bitrate": 130_000,
                        "contentLength": "300"
                    }
                ]
            }
        });
        let page = Url::parse("https://www.youtube.com/shorts/mz4XhvHKaAE").unwrap();
        extract(&page, &page, &document)
            .unwrap()
            .remove(0)
            .formats()
            .to_vec()
    }

    fn queued(ids: &[i64]) -> Vec<(DownloadId, i64)> {
        ids.iter()
            .map(|id| (DownloadId::new(*id).unwrap(), *id * 10))
            .collect()
    }

    #[test]
    fn a_waiting_download_moves_to_either_end_of_the_queue() {
        let waiting = queued(&[1, 2, 3]);
        let second = DownloadId::new(2).unwrap();

        assert_eq!(
            queue_move(&waiting, 90, second, QueueMove::Top),
            Some(vec![(second, 9)])
        );
        assert_eq!(
            queue_move(&waiting, 90, second, QueueMove::Bottom),
            Some(vec![(second, 91)])
        );
    }

    #[test]
    fn a_waiting_download_swaps_places_with_its_neighbour() {
        let waiting = queued(&[1, 2, 3]);
        let [first, second, third] = [1, 2, 3].map(|id| DownloadId::new(id).unwrap());

        assert_eq!(
            queue_move(&waiting, 30, second, QueueMove::Up),
            Some(vec![(second, 10), (first, 20)])
        );
        assert_eq!(
            queue_move(&waiting, 30, second, QueueMove::Down),
            Some(vec![(second, 30), (third, 20)])
        );
    }

    #[test]
    fn a_move_past_the_end_of_the_queue_changes_nothing() {
        let waiting = queued(&[1, 2]);
        let [first, second] = [1, 2].map(|id| DownloadId::new(id).unwrap());

        assert_eq!(
            queue_move(&waiting, 20, first, QueueMove::Up),
            Some(Vec::new())
        );
        assert_eq!(
            queue_move(&waiting, 20, first, QueueMove::Top),
            Some(Vec::new())
        );
        assert_eq!(
            queue_move(&waiting, 20, second, QueueMove::Down),
            Some(Vec::new())
        );
        assert_eq!(
            queue_move(&waiting, 20, second, QueueMove::Bottom),
            Some(Vec::new())
        );
    }

    #[test]
    fn only_a_waiting_download_can_move() {
        let waiting = queued(&[1, 2]);

        assert_eq!(
            queue_move(&waiting, 20, DownloadId::new(9).unwrap(), QueueMove::Top),
            None
        );
    }

    #[test]
    fn a_streamed_video_offers_each_height_once_with_its_original_sound() {
        let choices = sabr_choices(&streamed_formats());

        let labels: Vec<_> = choices.iter().map(|choice| choice.label.as_str()).collect();
        assert_eq!(labels, ["1080p", "720p"]);
        let (video, audio) = selection_formats(&choices[0].selection).unwrap();
        assert_eq!(video.itag, 137);
        assert_eq!((audio.itag, audio.xtags), (140, None));
        assert_eq!(choices[0].size, Some(2_300));
    }

    #[test]
    fn a_streamed_video_without_mp4_sound_offers_nothing() {
        let formats: Vec<_> = streamed_formats()
            .into_iter()
            .filter(StreamFormat::is_video)
            .collect();

        assert!(sabr_choices(&formats).is_empty());
    }

    fn job(url: &str, expected: Option<ResourceKind>) -> DownloadJob {
        let mut request = RequestContext::new(Url::parse(url).unwrap(), Vec::new());
        if let Some(kind) = expected {
            request = request.with_expected_kind(kind);
        }
        DownloadJob::new(
            DownloadId::new(1).unwrap(),
            NewDownload::new(
                request,
                DownloadDestination::new(
                    PathBuf::from("downloads"),
                    None,
                    FileConflictPolicy::Rename,
                ),
                DownloadOrigin::Desktop,
            ),
            OffsetDateTime::UNIX_EPOCH,
        )
    }

    /// YouTube lists one resolution in several codecs, each with its own size.
    fn youtube_formats() -> Vec<MediaVariant> {
        let format = |itag: u32, mime: &str, size: u64, bitrate: u64, height: Option<u32>| {
            let mut format = json!({
                "itag": itag,
                "url": format!("https://media.example/videoplayback?itag={itag}"),
                "mimeType": mime,
                "contentLength": size.to_string(),
                "bitrate": bitrate,
            });
            if let Some(height) = height {
                format["width"] = json!(height * 16 / 9);
                format["height"] = json!(height);
            }
            format
        };
        let document = json!({
            "videoDetails": { "videoId": "v", "title": "A trailer" },
            "streamingData": { "adaptiveFormats": [
                format(137, "video/mp4; codecs=\"avc1.640028\"", 16_000_000, 4_300_000, Some(1080)),
                format(299, "video/mp4; codecs=\"avc1.64002a\"", 21_000_000, 6_000_000, Some(1080)),
                format(248, "video/webm; codecs=\"vp9\"", 19_000_000, 2_600_000, Some(1080)),
                format(399, "video/mp4; codecs=\"av01.0.08M.08\"", 14_000_000, 2_200_000, Some(1080)),
                format(140, "audio/mp4; codecs=\"mp4a.40.2\"", 2_000_000, 130_000, None),
                format(251, "audio/webm; codecs=\"opus\"", 2_400_000, 150_000, None)
            ]}
        });
        let page = Url::parse("https://www.youtube.com/watch?v=v").unwrap();
        extract(&page, &page, &document)
            .unwrap()
            .remove(0)
            .variants()
            .to_vec()
    }

    #[test]
    fn a_stream_track_is_sized_from_formats_in_its_own_codecs() {
        let size = declared_size(
            &youtube_formats(),
            TrackKind::Video,
            Some((1920, 1080)),
            Some(4_500_000),
            Some("avc1.640028,mp4a.40.2"),
        );

        assert_eq!(size, Some(16_000_000 + 2_000_000));
    }

    #[test]
    fn several_matching_formats_are_told_apart_by_bitrate() {
        let size = declared_size(
            &youtube_formats(),
            TrackKind::Video,
            Some((1920, 1080)),
            Some(6_200_000),
            Some("avc1.64002a,mp4a.40.2"),
        );

        assert_eq!(size, Some(21_000_000 + 2_000_000));
    }

    #[test]
    fn no_size_is_claimed_when_the_formats_cannot_be_told_apart() {
        let size = declared_size(
            &youtube_formats(),
            TrackKind::Video,
            Some((1920, 1080)),
            None,
            Some("avc1.640028,mp4a.40.2"),
        );

        assert_eq!(size, None);
    }

    #[test]
    fn an_audio_track_uses_the_audio_format_in_its_codec() {
        let size = declared_size(
            &youtube_formats(),
            TrackKind::Audio,
            None,
            None,
            Some("opus"),
        );

        assert_eq!(size, Some(2_400_000));
    }

    #[test]
    fn a_second_claim_raises_the_window_that_is_already_shown() {
        let windows = WindowHosts::default();
        let (first, mut raised) = mpsc::unbounded_channel();
        let (second, _) = mpsc::unbounded_channel();

        assert!(windows.claim(Some(7), &first));
        assert!(!windows.claim(Some(7), &second));
        assert_eq!(raised.try_recv(), Ok(()));
        assert!(
            windows.claim(Some(8), &second),
            "other downloads are separate"
        );
        assert!(windows.claim(None, &second), "the main window is separate");
    }

    #[test]
    fn a_window_can_be_claimed_again_after_its_host_leaves() {
        let windows = WindowHosts::default();
        let (first, raised) = mpsc::unbounded_channel();
        let (second, _) = mpsc::unbounded_channel();

        assert!(windows.claim(Some(7), &first));
        windows.release(Some(7), &second);
        assert!(
            !windows.claim(Some(7), &second),
            "only the host releases its claim"
        );

        windows.release(Some(7), &first);
        assert!(windows.claim(Some(7), &second));

        let (third, _) = mpsc::unbounded_channel();
        assert!(windows.claim(Some(9), &first));
        drop(raised);
        assert!(
            windows.claim(Some(9), &third),
            "a host whose connection ended no longer holds its window"
        );
    }

    #[test]
    fn maps_common_download_types_to_extensions() {
        assert_eq!(
            content_type_extension("application/pdf; charset=binary"),
            Some("pdf")
        );
        assert_eq!(content_type_extension("application/zip"), Some("zip"));
        assert_eq!(
            content_type_extension(
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            ),
            Some("docx")
        );
    }

    #[test]
    fn a_suggested_filename_wins_over_the_page_title() {
        assert_eq!(
            preferred_capture_filename(Some("Quarterly report.pdf"), Some("Files"), Some("pdf"))
                .as_deref(),
            Some("Quarterly report.pdf")
        );
        assert_eq!(
            preferred_capture_filename(None, None, Some("pdf")).as_deref(),
            Some("download.pdf")
        );
        assert_eq!(filename_extension("report.pdf").as_deref(), Some("pdf"));
    }

    #[test]
    fn a_captured_stream_uses_the_stream_engine_without_a_manifest_extension() {
        let job = job("https://vd.example/video?sig=1", Some(ResourceKind::Hls));

        assert_eq!(job_engine(&job), JobEngine::Stream);
    }

    #[test]
    fn a_stream_job_keeps_its_engine_after_a_restart_clears_inspection() {
        let mut job = job("https://vd.example/video?sig=1", Some(ResourceKind::Dash));
        job.set_resource(
            ResourceDescriptor::new(ResourceKind::Dash, None, None),
            OffsetDateTime::UNIX_EPOCH,
        );
        job.transition_to(DownloadState::Cancelled, OffsetDateTime::UNIX_EPOCH)
            .unwrap();
        job.restart(OffsetDateTime::UNIX_EPOCH).unwrap();

        assert!(job.resource().is_none());
        assert_eq!(job_engine(&job), JobEngine::Stream);
    }

    #[test]
    fn an_unmarked_job_is_chosen_from_its_url() {
        assert_eq!(
            job_engine(&job("https://cdn.example/live/index.m3u8", None)),
            JobEngine::Stream
        );
        assert_eq!(
            job_engine(&job("https://cdn.example/files/archive.zip", None)),
            JobEngine::Http
        );
        assert_eq!(
            job_engine(&job(
                "https://cdn.example/raw/index.m3u8",
                Some(ResourceKind::File)
            )),
            JobEngine::Http
        );
    }

    #[test]
    fn capture_start_failures_reach_the_extension_as_specific_reasons() {
        assert_eq!(CaptureStartError::FormatGone.refusal(), Refusal::NoCapture);
        assert_eq!(
            CaptureStartError::Unsupported.refusal(),
            Refusal::UnsupportedMedia
        );
        assert_eq!(
            CaptureStartError::InvalidFolder.refusal(),
            Refusal::InvalidDestination
        );
        assert_eq!(
            CaptureStartError::NoSession.refusal(),
            Refusal::NoPlaybackSession
        );
    }
}
