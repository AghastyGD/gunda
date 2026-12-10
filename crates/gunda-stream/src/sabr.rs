//! Fetches a YouTube video and its sound over SABR with the session the
//! browser's player opened, then muxes them like separate DASH tracks.
//!
//! The session is the player's own request: its URL and protobuf body, which
//! carries the attestation token. It travels in the download's sealed
//! credentials under header names HTTP cannot send.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ::sabr::proto::FormatId;
use ::sabr::session::{Event, Position, Session, Track, requested_formats};
use ::sabr::ump::UmpReader;
use gunda_core::application::{
    DownloadCancellation, DownloadControlRequest, ExecutionInput, PreparedTransfer,
    TransferOutcome, TransferProgress,
};
use gunda_core::download::{
    DownloadDestination, DownloadFailure, DownloadId, ExecutionSelection, FailureKind,
    HeaderSensitivity, RequestContext, RequestHeader, ResolvedDestination, ResourceDescriptor,
    ResourceKind,
};
use gunda_http::{HttpClient, HttpError, partial_path, plan_destination};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::container::Container;
use crate::executor::{
    StreamStagedTransfer, checkpoint_track, cleanup_staging, finalization_failure, http_failure,
    load_resume, mux_failure, name_output, open_track, recovery_integrity, size_overflow,
    staging_failure, track_path, truncate_track,
};
use crate::mux::mux_mp4;
use crate::resume::{PlanFingerprint, ResumePersistence, StreamResumeState, TrackCheckpoint};

pub const SESSION_URL_HEADER: &str = ":sabr-url";
pub const SESSION_BODY_HEADER: &str = ":sabr-body";

const SELECTION_PREFIX: &str = "sabr:";

const MAX_SESSION_BODY_BYTES: usize = 64 * 1024;

const MAX_XTAGS_BYTES: usize = 40;

// Responses that store nothing before the download is called stalled.
const MAX_IDLE_RESPONSES: u32 = 3;

const MAX_BACKOFF: Duration = Duration::from_secs(30);

const PROTOBUF: &str = "application/x-protobuf";

/// One format of a YouTube video, as its player response lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SabrFormat {
    pub itag: i32,
    pub last_modified: u64,
    pub xtags: Option<String>,
    pub length: Option<u64>,
}

impl SabrFormat {
    fn id(&self) -> FormatId {
        FormatId {
            itag: Some(self.itag),
            last_modified: Some(self.last_modified),
            xtags: self.xtags.clone(),
        }
    }

    fn encode(&self) -> Option<String> {
        let xtags = self.xtags.as_deref().unwrap_or_default();
        if xtags.len() > MAX_XTAGS_BYTES
            || !xtags
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'='))
        {
            return None;
        }
        let length = self.length.map(|length| length.to_string());
        Some(format!(
            "{}.{}.{}.{xtags}",
            self.itag,
            self.last_modified,
            length.as_deref().unwrap_or_default()
        ))
    }

    fn decode(text: &str) -> Option<Self> {
        let mut fields = text.split('.');
        let itag = fields.next()?.parse().ok()?;
        let last_modified = fields.next()?.parse().ok()?;
        let length = match fields.next()? {
            "" => None,
            length => Some(length.parse().ok()?),
        };
        let xtags = Some(fields.next()?)
            .filter(|xtags| !xtags.is_empty())
            .map(str::to_owned);
        if fields.next().is_some() {
            return None;
        }
        Some(Self {
            itag,
            last_modified,
            xtags,
            length,
        })
    }
}

/// The selection that downloads `video` with `audio`, when both fit one.
#[must_use]
pub fn sabr_selection(video: &SabrFormat, audio: &SabrFormat) -> Option<ExecutionSelection> {
    ExecutionSelection::new(format!(
        "{SELECTION_PREFIX}{};{}",
        video.encode()?,
        audio.encode()?
    ))
    .ok()
}

/// The video and audio formats a SABR selection names.
#[must_use]
pub fn selection_formats(selection: &ExecutionSelection) -> Option<(SabrFormat, SabrFormat)> {
    let (video, audio) = selection
        .as_str()
        .strip_prefix(SELECTION_PREFIX)?
        .split_once(';')?;
    Some((SabrFormat::decode(video)?, SabrFormat::decode(audio)?))
}

/// The sealed credentials that carry a player's SABR session.
#[must_use]
pub fn session_headers(url: &Url, body: &[u8]) -> Option<Vec<RequestHeader>> {
    if !trusted_session_url(url) || body.is_empty() || body.len() > MAX_SESSION_BODY_BYTES {
        return None;
    }
    Some(vec![
        RequestHeader::new(
            SESSION_URL_HEADER,
            url.as_str(),
            HeaderSensitivity::Sensitive,
        ),
        RequestHeader::new(
            SESSION_BODY_HEADER,
            encode_hex(body),
            HeaderSensitivity::Sensitive,
        ),
    ])
}

/// The itag and modification time of each format a captured request names.
#[must_use]
pub fn session_formats(body: &[u8]) -> Vec<(i32, u64)> {
    requested_formats(body)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|format| Some((format.itag?, format.last_modified?)))
        .collect()
}

/// Where a player sends SABR requests.
#[must_use]
pub fn is_session_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.path() == "/videoplayback"
        && url
            .host_str()
            .is_some_and(|host| host.ends_with(".googlevideo.com"))
}

pub(crate) fn request_is_sabr(request: &RequestContext) -> bool {
    request
        .selection()
        .is_some_and(|selection| selection.as_str().starts_with(SELECTION_PREFIX))
}

#[cfg(not(test))]
fn trusted_session_url(url: &Url) -> bool {
    is_session_url(url)
}

#[cfg(test)]
fn trusted_session_url(url: &Url) -> bool {
    is_session_url(url) || url.host_str() == Some("127.0.0.1")
}

pub(crate) struct SabrTransfer {
    client: Arc<HttpClient>,
    id: DownloadId,
    url: Url,
    captured: Vec<u8>,
    headers: Vec<RequestHeader>,
    video: SabrFormat,
    audio: SabrFormat,
    destination: DownloadDestination,
    planned_destination: ResolvedDestination,
    resume_store: Option<Arc<dyn ResumePersistence>>,
    resume: Option<StreamResumeState>,
}

enum Fetched {
    Finished(u64),
    Stopped(u64),
}

enum Exchange {
    Answered,
    Stopped,
}

/// Both staging files, with what is stored and what has arrived since.
struct Staging {
    files: [File; 2],
    stored: [u64; 2],
    written: [u64; 2],
}

impl Staging {
    fn total(bytes: [u64; 2]) -> Result<u64, DownloadFailure> {
        bytes[0].checked_add(bytes[1]).ok_or_else(size_overflow)
    }

    async fn write(&mut self, track: Track, bytes: &[u8]) -> Result<(), DownloadFailure> {
        let index = track.index();
        self.files[index]
            .write_all(bytes)
            .await
            .map_err(staging_failure)?;
        let length = u64::try_from(bytes.len()).map_err(|_| size_overflow())?;
        self.written[index] = self.written[index]
            .checked_add(length)
            .ok_or_else(size_overflow)?;
        Ok(())
    }

    async fn drop_arriving(&mut self) -> Result<(), DownloadFailure> {
        for index in 0..2 {
            if self.written[index] != self.stored[index] {
                truncate_track(&mut self.files[index], self.stored[index]).await?;
                self.written[index] = self.stored[index];
            }
        }
        Ok(())
    }
}

impl SabrTransfer {
    pub(crate) async fn prepare(
        client: Arc<HttpClient>,
        resume_store: Option<Arc<dyn ResumePersistence>>,
        input: ExecutionInput,
    ) -> Result<Self, DownloadFailure> {
        let ExecutionInput {
            id,
            request,
            destination,
            ..
        } = input;
        let selection = request.selection().ok_or_else(unknown_selection)?;
        let (video, audio) = selection_formats(selection).ok_or_else(unknown_selection)?;
        let (url, captured) = session_of(request.headers()).ok_or_else(session_ended)?;
        if expired(&url) {
            return Err(session_ended());
        }

        let named = name_output(destination, request.url(), Some(Container::Mp4));
        let (destination, planned_destination) =
            plan_destination(id, request.url(), &named).map_err(finalization_failure)?;
        let resume = match &resume_store {
            Some(store) => Some(
                load_resume(
                    store.as_ref(),
                    id,
                    PlanFingerprint::of_selection(b"sabr", selection),
                    Track::ALL.len(),
                )
                .await?,
            ),
            None => None,
        };

        Ok(Self {
            client,
            id,
            url,
            captured,
            headers: sent_headers(&request),
            video,
            audio,
            destination,
            planned_destination,
            resume_store,
            resume,
        })
    }

    async fn fetch(
        &self,
        paths: &[PathBuf; 2],
        progress: &TransferProgress,
        cancellation: &DownloadCancellation,
    ) -> Result<Fetched, DownloadFailure> {
        let mut resume = self.resume.clone();
        let checkpoints = Track::ALL.map(|track| {
            resume
                .as_ref()
                .and_then(|state| state.tracks().get(track.index()).copied())
                .unwrap_or_else(TrackCheckpoint::start)
        });
        let positions = [position_of(checkpoints[0])?, position_of(checkpoints[1])?];
        let mut session = Session::new(&self.captured, self.video.id(), self.audio.id(), positions)
            .map_err(|_| session_ended())?;
        let stored = checkpoints.map(|checkpoint| checkpoint.durable_bytes());
        let mut staging = Staging {
            files: [
                open_track(&paths[0], stored[0], resume.is_some()).await?,
                open_track(&paths[1], stored[1], resume.is_some()).await?,
            ],
            stored,
            written: stored,
        };
        let mut base = self.url.clone();
        let mut idle = 0;

        for number in 1_u64.. {
            if session.is_finished() {
                return Ok(Fetched::Finished(Staging::total(staging.stored)?));
            }
            if cancellation.is_requested() {
                return Ok(Fetched::Stopped(Staging::total(staging.stored)?));
            }

            let before = Track::ALL.map(|track| session.position(track));
            let exchanged = self
                .exchange(
                    &mut session,
                    &mut staging,
                    &mut base,
                    number,
                    progress,
                    cancellation,
                )
                .await;
            staging.drop_arriving().await?;
            session.abandon_arriving();
            self.checkpoint(&mut staging, &session, &mut resume).await?;
            progress.report_written(Staging::total(staging.stored)?);

            match exchanged? {
                Exchange::Stopped => return Ok(Fetched::Stopped(Staging::total(staging.stored)?)),
                Exchange::Answered => {}
            }
            if Track::ALL.map(|track| session.position(track)) == before {
                idle += 1;
                if idle >= MAX_IDLE_RESPONSES {
                    return Err(stalled());
                }
            } else {
                idle = 0;
            }

            let backoff = Duration::from_millis(session.backoff_ms().into()).min(MAX_BACKOFF);
            if !backoff.is_zero() {
                tokio::select! {
                    biased;

                    () = cancellation.stopped() => {}
                    () = tokio::time::sleep(backoff) => {}
                }
            }
        }

        unreachable!("the request counter does not run out")
    }

    /// Sends one request and stores what its response completes.
    async fn exchange(
        &self,
        session: &mut Session,
        staging: &mut Staging,
        base: &mut Url,
        number: u64,
        progress: &TransferProgress,
        cancellation: &DownloadCancellation,
    ) -> Result<Exchange, DownloadFailure> {
        let request = RequestContext::new(numbered(base, number), self.headers.clone());
        let mut body = tokio::select! {
            biased;

            () = cancellation.stopped() => return Ok(Exchange::Stopped),
            body = self.client.post(&request, PROTOBUF, session.request_body()) => {
                body.map_err(post_failure)?
            }
        };
        let mut reader = UmpReader::new();

        loop {
            let chunk = tokio::select! {
                biased;

                () = cancellation.stopped() => return Ok(Exchange::Stopped),
                chunk = body.next_chunk() => chunk.map_err(post_failure)?,
            };
            let Some(chunk) = chunk else {
                return Ok(Exchange::Answered);
            };
            reader.push(&chunk);

            while let Some(part) = reader.next_part().map_err(|_| unreadable())? {
                match session.handle(&part).map_err(|_| unreadable())? {
                    Some(Event::Data { track, bytes }) => {
                        staging.write(track, bytes).await?;
                        progress.report_written(Staging::total(staging.written)?);
                    }
                    Some(Event::SegmentEnd { track }) => {
                        staging.stored[track.index()] = staging.written[track.index()];
                    }
                    Some(Event::Redirect(target)) => {
                        *base = Url::parse(&target)
                            .ok()
                            .filter(trusted_session_url)
                            .ok_or_else(unreadable)?;
                    }
                    Some(Event::Reload | Event::Rejected) => return Err(session_ended()),
                    Some(Event::Failed) => return Err(server_failure()),
                    _ => {}
                }
            }
        }
    }

    async fn checkpoint(
        &self,
        staging: &mut Staging,
        session: &Session,
        resume: &mut Option<StreamResumeState>,
    ) -> Result<(), DownloadFailure> {
        for track in Track::ALL {
            let index = track.index();
            let position = session.position(track);
            let checkpoint = TrackCheckpoint::new(
                usize::try_from(position.segment).map_err(|_| unreadable())?,
                staging.stored[index],
            )
            .with_position_ms(u64::try_from(position.end_ms).map_err(|_| unreadable())?);
            let mut state = resume.as_mut();
            checkpoint_track(
                &mut staging.files[index],
                self.id,
                self.resume_store.as_deref(),
                &mut state,
                u8::try_from(index).map_err(|_| unreadable())?,
                checkpoint,
            )
            .await?;
        }
        Ok(())
    }
}

impl PreparedTransfer for SabrTransfer {
    type Staged = StreamStagedTransfer;

    fn resource(&self) -> ResourceDescriptor {
        ResourceDescriptor::new(ResourceKind::Dash, None, Some("video/mp4".to_owned()))
    }

    fn total_bytes(&self) -> Option<u64> {
        self.video.length?.checked_add(self.audio.length?)
    }

    // The listed lengths are of whole files; SABR sends their segments.
    fn total_bytes_is_estimated(&self) -> bool {
        true
    }

    fn starting_bytes(&self) -> u64 {
        self.resume
            .as_ref()
            .map_or(0, StreamResumeState::starting_bytes)
    }

    fn supports_pause(&self) -> bool {
        self.resume.is_some()
    }

    fn stopped_progress_may_rewind(&self) -> bool {
        true
    }

    fn planned_destination(&self) -> ResolvedDestination {
        self.planned_destination.clone()
    }

    async fn transfer_controlled(
        self,
        progress: TransferProgress,
        cancellation: DownloadCancellation,
    ) -> Result<TransferOutcome<Self::Staged>, DownloadFailure> {
        let directory = self.destination.directory().to_path_buf();
        let paths = [
            track_path(&directory, self.id, 0),
            track_path(&directory, self.id, 1),
        ];

        let written = match self.fetch(&paths, &progress, &cancellation).await {
            Ok(Fetched::Finished(written)) => written,
            Ok(Fetched::Stopped(written)) => {
                if cancellation.request_kind() == Some(DownloadControlRequest::Cancel) {
                    cleanup_staging(&paths, self.resume_store.as_deref(), self.id).await;
                }
                return Ok(TransferOutcome::Stopped {
                    written_bytes: written,
                });
            }
            Err(failure) => {
                if self.resume.is_none() {
                    cleanup_staging(&paths, None, self.id).await;
                }
                return Err(failure);
            }
        };

        let combined = mux_mp4(&paths[0], &paths[1], &partial_path(&directory, self.id))
            .await
            .map_err(mux_failure)?;

        Ok(TransferOutcome::Finished(StreamStagedTransfer {
            id: self.id,
            destination: self.destination,
            written_bytes: written,
            published_bytes: combined,
            content_type: Some("video/mp4".to_owned()),
            resume_store: self.resume_store,
            staging_paths: paths.to_vec(),
        }))
    }
}

fn session_of(headers: &[RequestHeader]) -> Option<(Url, Vec<u8>)> {
    let value = |name: &str| {
        headers
            .iter()
            .find(|header| header.name() == name)
            .map(RequestHeader::value)
    };
    let url = Url::parse(value(SESSION_URL_HEADER)?)
        .ok()
        .filter(trusted_session_url)?;
    let body = decode_hex(value(SESSION_BODY_HEADER)?)?;
    (!body.is_empty() && body.len() <= MAX_SESSION_BODY_BYTES).then_some((url, body))
}

// A player sends its page's origin and its own agent; cookies stay with the page.
fn sent_headers(request: &RequestContext) -> Vec<RequestHeader> {
    let mut headers: Vec<RequestHeader> = request
        .headers()
        .iter()
        .filter(|header| header.name().eq_ignore_ascii_case("user-agent"))
        .take(1)
        .cloned()
        .collect();
    let page = request.url();
    if page.scheme() == "https" {
        let origin = page.origin().ascii_serialization();
        headers.push(RequestHeader::new(
            "referer",
            format!("{origin}/"),
            HeaderSensitivity::Public,
        ));
        headers.push(RequestHeader::new(
            "origin",
            origin,
            HeaderSensitivity::Public,
        ));
    }
    headers
}

fn numbered(base: &Url, number: u64) -> Url {
    let query: Vec<(String, String)> = base
        .query_pairs()
        .filter(|(name, _)| name != "rn")
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    let mut url = base.clone();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(query)
        .append_pair("rn", &number.to_string());
    url
}

fn expired(url: &Url) -> bool {
    let Some(expire) = url
        .query_pairs()
        .find(|(name, _)| name == "expire")
        .and_then(|(_, value)| value.parse::<u64>().ok())
    else {
        return false;
    };
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|now| now.as_secs() >= expire)
}

fn position_of(checkpoint: TrackCheckpoint) -> Result<Position, DownloadFailure> {
    let invalid = || recovery_integrity("saved progress does not match this presentation");
    Ok(Position {
        initialized: checkpoint.durable_bytes() > 0,
        segment: i32::try_from(checkpoint.next_resource()).map_err(|_| invalid())?,
        end_ms: i64::try_from(checkpoint.position_ms()).map_err(|_| invalid())?,
    })
}

fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    text
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

fn post_failure(error: HttpError) -> DownloadFailure {
    match error {
        HttpError::UnexpectedStatus(401 | 403) => session_ended(),
        error => http_failure(error),
    }
}

fn session_ended() -> DownloadFailure {
    DownloadFailure::new(
        FailureKind::Authentication,
        "Play the video in your browser again, then retry.",
        false,
    )
}

fn unknown_selection() -> DownloadFailure {
    DownloadFailure::new(
        FailureKind::InvalidResponse,
        "the selected quality is no longer available",
        false,
    )
}

fn unreadable() -> DownloadFailure {
    DownloadFailure::new(
        FailureKind::InvalidResponse,
        "the video server sent a response that could not be read",
        false,
    )
}

fn server_failure() -> DownloadFailure {
    DownloadFailure::new(
        FailureKind::Network,
        "the video server reported an error",
        true,
    )
}

fn stalled() -> DownloadFailure {
    DownloadFailure::new(FailureKind::Network, "the video stopped arriving", true)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;

    use ::sabr::proto::{
        BufferedRange, FormatInitializationMetadata, MediaHeader, VideoPlaybackAbrRequest,
    };
    use ::sabr::ump::{PartType, write_part};
    use gunda_core::application::{
        DownloadExecutor, RepositoryError, RepositoryErrorKind, StagedTransfer,
    };
    use gunda_core::download::{DownloadProgress, FileConflictPolicy};
    use prost::Message;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use super::*;
    use crate::StreamResumeStore;
    use crate::executor::StreamExecutor;
    use crate::mux::tests::{audio_track, video_track};

    const VIDEO: i32 = 137;
    const AUDIO: i32 = 140;

    #[derive(Clone, Default)]
    struct MemoryStore {
        state: Arc<Mutex<Option<StreamResumeState>>>,
    }

    impl StreamResumeStore for MemoryStore {
        async fn initialize(
            &self,
            _id: DownloadId,
            fingerprint: PlanFingerprint,
            track_count: usize,
        ) -> Result<StreamResumeState, RepositoryError> {
            let state = StreamResumeState::new(
                fingerprint,
                (0..track_count).map(|_| TrackCheckpoint::start()).collect(),
            )
            .map_err(|_| RepositoryError::new(RepositoryErrorKind::InvalidData, "bad state"))?;
            *self.state.lock().unwrap() = Some(state.clone());
            Ok(state)
        }

        async fn find(
            &self,
            _id: DownloadId,
        ) -> Result<Option<StreamResumeState>, RepositoryError> {
            Ok(self.state.lock().unwrap().clone())
        }

        async fn save_checkpoint(
            &self,
            _id: DownloadId,
            state: &StreamResumeState,
        ) -> Result<StreamResumeState, RepositoryError> {
            *self.state.lock().unwrap() = Some(state.clone());
            Ok(state.clone())
        }

        async fn clear(&self, _id: DownloadId) -> Result<(), RepositoryError> {
            *self.state.lock().unwrap() = None;
            Ok(())
        }
    }

    fn format(itag: i32) -> SabrFormat {
        SabrFormat {
            itag,
            last_modified: 1_700_000_000_000_000 + u64::try_from(itag).unwrap(),
            xtags: None,
            length: Some(1000),
        }
    }

    /// The top-level boxes of a fixture track: the initialization, then each
    /// fragment as one segment.
    fn segments(file: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
        let mut boxes = Vec::new();
        let mut rest = file;
        while rest.len() >= 8 {
            let size = usize::try_from(u32::from_be_bytes(rest[..4].try_into().unwrap())).unwrap();
            boxes.push(rest[..size].to_vec());
            rest = &rest[size..];
        }
        let init = boxes[..2].concat();
        let fragments = boxes[2..].chunks(2).map(<[Vec<u8>]>::concat).collect();
        (init, fragments)
    }

    struct Response {
        parts: Vec<u8>,
        next_id: u8,
    }

    impl Response {
        fn new() -> Self {
            Self {
                parts: Vec::new(),
                next_id: 0,
            }
        }

        fn metadata(mut self, itag: i32, end_segment: i64) -> Self {
            let metadata = FormatInitializationMetadata {
                format_id: Some(format(itag).id()),
                end_segment_num: Some(end_segment),
                end_time_ms: Some(end_segment * 1000),
                ..Default::default()
            };
            write_part(
                PartType::FORMAT_INITIALIZATION_METADATA,
                &metadata.encode_to_vec(),
                &mut self.parts,
            )
            .unwrap();
            self
        }

        fn segment(mut self, itag: i32, number: Option<i32>, bytes: &[u8]) -> Self {
            let id = self.next_id;
            self.next_id += 1;
            let header = MediaHeader {
                header_id: Some(id.into()),
                itag: Some(itag),
                lmt: Some(format(itag).last_modified),
                is_initialization_segment: Some(number.is_none()),
                segment_num: number,
                start_ms: Some(i64::from(number.unwrap_or(1) - 1) * 1000),
                duration_ms: Some(1000),
                ..Default::default()
            };
            write_part(
                PartType::MEDIA_HEADER,
                &header.encode_to_vec(),
                &mut self.parts,
            )
            .unwrap();
            let mut media = vec![id];
            media.extend_from_slice(bytes);
            write_part(PartType::MEDIA, &media, &mut self.parts).unwrap();
            write_part(PartType::MEDIA_END, &[id], &mut self.parts).unwrap();
            self
        }
    }

    /// Serves one response per request, handing each request body to the test.
    /// A `None` response holds the request open.
    async fn serve(
        responses: Vec<Option<Vec<u8>>>,
    ) -> (Url, mpsc::UnboundedReceiver<VideoPlaybackAbrRequest>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (bodies, received) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut held = Vec::new();
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                let body_start = loop {
                    let read = socket.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let head = String::from_utf8_lossy(&request[..body_start]).to_ascii_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                while request.len() < body_start + length {
                    let read = socket.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..read]);
                }
                let body = &request[body_start..body_start + length];
                let _ = bodies.send(VideoPlaybackAbrRequest::decode(body).unwrap());
                let Some(parts) = response else {
                    held.push(socket);
                    continue;
                };
                let mut reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.yt-ump\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    parts.len()
                )
                .into_bytes();
                reply.extend_from_slice(&parts);
                socket.write_all(&reply).await.unwrap();
            }
            std::future::pending::<()>().await;
        });
        let url = Url::parse(&format!(
            "http://127.0.0.1:{}/videoplayback?sabr=1&expire=4000000000&rn=7",
            address.port()
        ))
        .unwrap();
        (url, received)
    }

    fn input(session: &Url, directory: &Path) -> ExecutionInput {
        let captured = VideoPlaybackAbrRequest {
            video_playback_ustreamer_config: Some(vec![1, 2, 3]),
            ..Default::default()
        }
        .encode_to_vec();
        let mut headers = session_headers(session, &captured).unwrap();
        headers.push(RequestHeader::new(
            "cookie",
            "SID=secret",
            HeaderSensitivity::Sensitive,
        ));
        ExecutionInput {
            id: DownloadId::new(1).unwrap(),
            request: RequestContext::new(
                Url::parse("https://www.youtube.com/watch?v=abc").unwrap(),
                headers,
            )
            .with_selection(sabr_selection(&format(VIDEO), &format(AUDIO)).unwrap()),
            destination: DownloadDestination::new(
                directory.to_path_buf(),
                Some("video.mp4".to_owned()),
                FileConflictPolicy::Fail,
            ),
            progress: DownloadProgress::default(),
            resource: None,
            resolved_destination: None,
        }
    }

    fn ranges(request: &VideoPlaybackAbrRequest) -> Vec<(Option<i32>, i32, i64)> {
        request
            .buffered_ranges
            .iter()
            .map(|range: &BufferedRange| {
                (
                    range.format_id.itag,
                    range.end_segment_index,
                    range.duration_ms,
                )
            })
            .collect()
    }

    #[test]
    fn a_selection_names_both_formats() {
        let mut audio = format(AUDIO);
        audio.xtags = Some("CggKA2RyYxIBMQ".to_owned());
        audio.length = None;

        let selection = sabr_selection(&format(VIDEO), &audio).unwrap();

        assert_eq!(selection_formats(&selection), Some((format(VIDEO), audio)));
    }

    #[test]
    fn a_session_outside_youtube_is_refused() {
        let elsewhere = Url::parse("https://example.com/videoplayback").unwrap();
        let youtube = Url::parse("https://rr1---sn-abc.googlevideo.com/videoplayback").unwrap();

        assert!(session_headers(&elsewhere, b"body").is_none());
        assert!(is_session_url(&youtube));
        assert!(session_headers(&youtube, b"").is_none());
    }

    #[tokio::test]
    async fn both_tracks_arrive_and_are_combined_into_one_file() {
        let (video_init, video) = segments(&video_track());
        let (audio_init, audio) = segments(&audio_track());
        let first = Response::new()
            .metadata(VIDEO, 2)
            .metadata(AUDIO, 1)
            .segment(VIDEO, None, &video_init)
            .segment(AUDIO, None, &audio_init)
            .segment(VIDEO, Some(1), &video[0])
            .segment(AUDIO, Some(1), &audio[0]);
        let second = Response::new().segment(VIDEO, Some(2), &video[1]);
        let (session, mut requests) = serve(vec![Some(first.parts), Some(second.parts)]).await;
        let directory = tempdir().unwrap();
        let executor =
            StreamExecutor::with_resume_store(HttpClient::new().unwrap(), MemoryStore::default());

        let prepared = executor
            .prepare(input(&session, directory.path()))
            .await
            .unwrap();
        let TransferOutcome::Finished(staged) = prepared
            .transfer_controlled(TransferProgress::disabled(), DownloadCancellation::new())
            .await
            .unwrap()
        else {
            panic!("the download must finish");
        };
        let output = staged.finalize().await.unwrap();

        let file = std::fs::read(output.destination.final_path()).unwrap();
        assert!(file.windows(4).any(|kind| kind == b"moov"));
        let first = requests.recv().await.unwrap();
        let second = requests.recv().await.unwrap();
        assert_eq!(first.selected_video_format_ids, [format(VIDEO).id()]);
        assert_eq!(first.selected_audio_format_ids, [format(AUDIO).id()]);
        assert_eq!(first.video_playback_ustreamer_config, Some(vec![1, 2, 3]));
        assert_eq!(
            ranges(&second),
            [(Some(VIDEO), 1, 1000), (Some(AUDIO), 1, 1000)]
        );
        assert_eq!(second.initialization_format_ids.len(), 2);
    }

    #[tokio::test]
    async fn a_paused_download_resumes_after_its_last_stored_segment() {
        let (video_init, video) = segments(&video_track());
        let (audio_init, audio) = segments(&audio_track());
        let first = Response::new()
            .metadata(VIDEO, 2)
            .metadata(AUDIO, 1)
            .segment(VIDEO, None, &video_init)
            .segment(AUDIO, None, &audio_init)
            .segment(VIDEO, Some(1), &video[0])
            .segment(AUDIO, Some(1), &audio[0]);
        let resumed = Response::new()
            .metadata(VIDEO, 2)
            .metadata(AUDIO, 1)
            .segment(VIDEO, None, &video_init)
            .segment(VIDEO, Some(2), &video[1]);
        let (session, mut requests) =
            serve(vec![Some(first.parts), None, Some(resumed.parts)]).await;
        let directory = tempdir().unwrap();
        let store = MemoryStore::default();
        let executor = StreamExecutor::with_resume_store(HttpClient::new().unwrap(), store.clone());
        let cancellation = DownloadCancellation::new();
        cancellation.set_pause_supported(true);

        let prepared = executor
            .prepare(input(&session, directory.path()))
            .await
            .unwrap();
        assert!(prepared.supports_pause());
        let running = tokio::spawn(
            prepared.transfer_controlled(TransferProgress::disabled(), cancellation.clone()),
        );
        requests.recv().await.unwrap();
        requests.recv().await.unwrap();
        assert!(cancellation.request_pause());
        let outcome = running.await.unwrap().unwrap();

        let stored =
            u64::try_from(video_init.len() + video[0].len() + audio_init.len() + audio[0].len())
                .unwrap();
        assert!(matches!(
            outcome,
            TransferOutcome::Stopped { written_bytes } if written_bytes == stored
        ));
        let state = store.state.lock().unwrap().clone().unwrap();
        assert_eq!(state.tracks()[0].next_resource(), 1);
        assert_eq!(state.tracks()[0].position_ms(), 1000);

        let prepared = executor
            .prepare(input(&session, directory.path()))
            .await
            .unwrap();
        assert_eq!(prepared.starting_bytes(), stored);
        let TransferOutcome::Finished(staged) = prepared
            .transfer_controlled(TransferProgress::disabled(), DownloadCancellation::new())
            .await
            .unwrap()
        else {
            panic!("the resumed download must finish");
        };
        staged.finalize().await.unwrap();

        let resumed = requests.recv().await.unwrap();
        assert_eq!(
            ranges(&resumed),
            [(Some(VIDEO), 1, 1000), (Some(AUDIO), 1, 1000)]
        );
        assert!(resumed.initialization_format_ids.is_empty());
        let file = std::fs::read(directory.path().join("video.mp4")).unwrap();
        assert!(file.windows(4).any(|kind| kind == b"moov"));
    }

    #[tokio::test]
    async fn an_expired_session_asks_for_the_video_again() {
        let session = Url::parse("http://127.0.0.1:9/videoplayback?sabr=1&expire=1000").unwrap();
        let directory = tempdir().unwrap();
        let executor = StreamExecutor::new(HttpClient::new().unwrap());

        let Err(failure) = executor.prepare(input(&session, directory.path())).await else {
            panic!("an expired session must not start");
        };

        assert_eq!(failure.kind(), FailureKind::Authentication);
    }

    #[tokio::test]
    async fn a_reload_request_ends_the_session() {
        let mut parts = Vec::new();
        write_part(PartType::RELOAD_PLAYER_RESPONSE, &[], &mut parts).unwrap();
        let (session, _requests) = serve(vec![Some(parts)]).await;
        let directory = tempdir().unwrap();
        let executor = StreamExecutor::new(HttpClient::new().unwrap());

        let prepared = executor
            .prepare(input(&session, directory.path()))
            .await
            .unwrap();
        let Err(failure) = prepared
            .transfer_controlled(TransferProgress::disabled(), DownloadCancellation::new())
            .await
        else {
            panic!("a reload request must end the download");
        };

        assert_eq!(failure.kind(), FailureKind::Authentication);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
