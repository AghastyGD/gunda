//! One video and one audio format fetched over SABR, without IO: the caller
//! sends [`Session::request_body`] and feeds each response part back.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fmt;

use prost::{DecodeError, Message};

use crate::proto::{
    BufferedRange, ClientAbrState, FormatId, FormatInitializationMetadata, MediaHeader,
    NextRequestPolicy, SabrContext, SabrContextUpdate, SabrRedirect, StreamProtectionStatus,
    VideoPlaybackAbrRequest,
};
use crate::ump::{Part, PartType};

// SABR numbers media segments from 1.
const FIRST_SEGMENT: i32 = 1;

const REJECTED: i32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Track {
    Video,
    Audio,
}

impl Track {
    pub const ALL: [Self; 2] = [Self::Video, Self::Audio];

    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Video => 0,
            Self::Audio => 1,
        }
    }
}

/// How much of a track is already stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Position {
    pub initialized: bool,
    /// The last stored media segment, or 0 before the first.
    pub segment: i32,
    /// Media time where the stored segments end.
    pub end_ms: i64,
}

#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event<'a> {
    /// Bytes of the current segment of a track, to append after what is stored.
    Data { track: Track, bytes: &'a [u8] },
    /// The track's current segment arrived whole.
    SegmentEnd { track: Track },
    /// Later requests go to this URL.
    Redirect(String),
    /// The server wants a new player response, so this session is over.
    Reload,
    /// The server refused this session's attestation.
    Rejected,
    /// The server reported an error for the request.
    Failed,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum SessionError {
    Malformed(DecodeError),
    /// A part that must carry data was empty.
    Truncated,
}

impl fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(_) => formatter.write_str("a SABR message could not be decoded"),
            Self::Truncated => formatter.write_str("a SABR part was empty"),
        }
    }
}

impl Error for SessionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Malformed(error) => Some(error),
            Self::Truncated => None,
        }
    }
}

impl From<DecodeError> for SessionError {
    fn from(error: DecodeError) -> Self {
        Self::Malformed(error)
    }
}

#[derive(Clone, Debug)]
struct TrackState {
    format: FormatId,
    stored: Position,
    first_segment: i32,
    /// The next media segment to accept, past those still arriving.
    next_segment: i32,
    end_segment: Option<i64>,
    end_ms: Option<i64>,
}

impl TrackState {
    fn finished(&self) -> bool {
        self.end_segment
            .is_some_and(|end| i64::from(self.stored.segment) >= end)
            || (self.end_segment.is_none()
                && self
                    .end_ms
                    .is_some_and(|end| self.stored.segment > 0 && self.stored.end_ms >= end))
    }
}

#[derive(Clone, Copy, Debug)]
struct Arriving {
    track: Track,
    segment: Option<i32>,
    end_ms: i64,
}

#[derive(Clone)]
pub struct Session {
    template: VideoPlaybackAbrRequest,
    tracks: [TrackState; 2],
    arriving: HashMap<u32, Arriving>,
    cookie: Option<Vec<u8>>,
    contexts: BTreeMap<i32, SabrContextUpdate>,
    backoff_ms: u32,
}

impl Session {
    /// Starts from a request the browser sent, keeping its client and attestation.
    ///
    /// # Errors
    ///
    /// Fails when `captured` is not a SABR request.
    pub fn new(
        captured: &[u8],
        video: FormatId,
        audio: FormatId,
        stored: [Position; 2],
    ) -> Result<Self, SessionError> {
        let template = VideoPlaybackAbrRequest::decode(captured)?;
        let cookie = template
            .streamer_context
            .as_ref()
            .and_then(|context| context.playback_cookie.clone());
        let track = |format: FormatId, stored: Position| TrackState {
            format,
            stored,
            first_segment: FIRST_SEGMENT,
            next_segment: stored.segment + 1,
            end_segment: None,
            end_ms: None,
        };

        Ok(Self {
            template,
            tracks: [track(video, stored[0]), track(audio, stored[1])],
            arriving: HashMap::new(),
            cookie,
            contexts: BTreeMap::new(),
            backoff_ms: 0,
        })
    }

    #[must_use]
    pub fn request_body(&self) -> Vec<u8> {
        let mut request = self.template.clone();
        let [video, audio] = &self.tracks;

        request.selected_video_format_ids = vec![video.format.clone()];
        request.selected_audio_format_ids = vec![audio.format.clone()];
        // A format named here gets no initialization metadata, so one stored
        // before a restart is named only after the server described it again.
        request.initialization_format_ids = self
            .tracks
            .iter()
            .filter(|track| track.stored.initialized && track.end_segment.is_some())
            .map(|track| track.format.clone())
            .collect();
        request.buffered_ranges = self
            .tracks
            .iter()
            .filter(|track| track.stored.segment > 0)
            .map(|track| BufferedRange {
                format_id: track.format.clone(),
                start_time_ms: 0,
                duration_ms: track.stored.end_ms,
                start_segment_index: track.first_segment,
                end_segment_index: track.stored.segment,
                time_range: None,
            })
            .collect();
        request.client_abr_state = Some(ClientAbrState {
            player_time_ms: Some(self.player_time_ms()),
            enabled_track_types_bitfield: Some(0),
            ..request.client_abr_state.unwrap_or_default()
        });
        if let Some(context) = request.streamer_context.as_mut() {
            context.playback_cookie.clone_from(&self.cookie);
            context.sabr_contexts = self
                .contexts
                .values()
                .map(|update| SabrContext {
                    kind: update.kind,
                    value: update.value.clone(),
                })
                .collect();
            context.unsent_sabr_contexts.clear();
        }

        request.encode_to_vec()
    }

    /// Reads one response part.
    ///
    /// # Errors
    ///
    /// Fails when a part the session relies on cannot be decoded.
    pub fn handle<'a>(&mut self, part: &'a Part) -> Result<Option<Event<'a>>, SessionError> {
        let payload = part.payload();

        match part.kind() {
            PartType::FORMAT_INITIALIZATION_METADATA => {
                let metadata = FormatInitializationMetadata::decode(payload)?;
                if let Some(format) = &metadata.format_id
                    && let Some(track) = self.track_of(format.itag, format.last_modified, None)
                {
                    let state = &mut self.tracks[track.index()];
                    state.end_segment = metadata.end_segment_num;
                    state.end_ms = metadata.end_time_ms;
                }
                Ok(None)
            }
            PartType::MEDIA_HEADER => {
                let header = MediaHeader::decode(payload)?;
                self.open(&header);
                Ok(None)
            }
            PartType::MEDIA => {
                let (&id, bytes) = payload.split_first().ok_or(SessionError::Truncated)?;
                Ok(self
                    .arriving
                    .get(&u32::from(id))
                    .map(|arriving| Event::Data {
                        track: arriving.track,
                        bytes,
                    }))
            }
            PartType::MEDIA_END => {
                let &id = payload.first().ok_or(SessionError::Truncated)?;
                let Some(arriving) = self.arriving.remove(&u32::from(id)) else {
                    return Ok(None);
                };
                let stored = &mut self.tracks[arriving.track.index()].stored;
                match arriving.segment {
                    Some(segment) => {
                        stored.segment = segment;
                        stored.end_ms = arriving.end_ms;
                    }
                    None => stored.initialized = true,
                }
                Ok(Some(Event::SegmentEnd {
                    track: arriving.track,
                }))
            }
            PartType::NEXT_REQUEST_POLICY => {
                let policy = NextRequestPolicy::decode(payload)?;
                if policy.playback_cookie.is_some() {
                    self.cookie = policy.playback_cookie;
                }
                self.backoff_ms = policy
                    .backoff_time_ms
                    .and_then(|backoff| u32::try_from(backoff).ok())
                    .unwrap_or(0);
                Ok(None)
            }
            PartType::SABR_CONTEXT_UPDATE => {
                let update = SabrContextUpdate::decode(payload)?;
                if let Some(kind) = update.kind {
                    self.contexts.insert(kind, update);
                }
                Ok(None)
            }
            PartType::SABR_REDIRECT => Ok(SabrRedirect::decode(payload)?.url.map(Event::Redirect)),
            PartType::STREAM_PROTECTION_STATUS => {
                let status = StreamProtectionStatus::decode(payload)?;
                Ok((status.status == Some(REJECTED)).then_some(Event::Rejected))
            }
            PartType::RELOAD_PLAYER_RESPONSE => Ok(Some(Event::Reload)),
            PartType::SABR_ERROR => Ok(Some(Event::Failed)),
            _ => Ok(None),
        }
    }

    /// Forgets segments that were still arriving when a response ended early.
    pub fn abandon_arriving(&mut self) {
        self.arriving.clear();
        for track in &mut self.tracks {
            track.next_segment = track.stored.segment + 1;
        }
    }

    #[must_use]
    pub const fn position(&self, track: Track) -> Position {
        self.tracks[track.index()].stored
    }

    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.tracks.iter().all(TrackState::finished)
    }

    /// How long the server asked to wait before the next request.
    #[must_use]
    pub const fn backoff_ms(&self) -> u32 {
        self.backoff_ms
    }

    fn open(&mut self, header: &MediaHeader) {
        let Some(id) = header.header_id else {
            return;
        };
        let format = header.format_id.as_ref();
        let itag = header
            .itag
            .or_else(|| format.and_then(|format| format.itag));
        let lmt = header
            .lmt
            .or_else(|| format.and_then(|format| format.last_modified));
        let xtags = header
            .xtags
            .as_deref()
            .or_else(|| format.and_then(|format| format.xtags.as_deref()));
        let Some(track) = self.track_of(itag, lmt, xtags) else {
            return;
        };
        let busy = self.arriving.values().any(|open| open.track == track);
        let state = &mut self.tracks[track.index()];

        let arriving = if header.is_initialization_segment == Some(true) {
            if state.stored.initialized || busy {
                return;
            }
            Arriving {
                track,
                segment: None,
                end_ms: 0,
            }
        } else {
            let Some(segment) = header.segment_num else {
                return;
            };
            let first = state.stored.segment == 0 && state.next_segment == 1;
            // A gap would corrupt the file; the buffered ranges ask for it again.
            if !state.stored.initialized || !(first || segment == state.next_segment) {
                return;
            }
            if first {
                state.first_segment = segment;
            }
            state.next_segment = segment + 1;
            Arriving {
                track,
                segment: Some(segment),
                end_ms: header
                    .start_ms
                    .unwrap_or(0)
                    .saturating_add(header.duration_ms.unwrap_or(0)),
            }
        };
        self.arriving.insert(id, arriving);
    }

    fn track_of(&self, itag: Option<i32>, lmt: Option<u64>, xtags: Option<&str>) -> Option<Track> {
        Track::ALL.into_iter().find(|track| {
            let format = &self.tracks[track.index()].format;
            itag.is_some()
                && format.itag == itag
                && (lmt.is_none() || format.last_modified.is_none() || format.last_modified == lmt)
                && (xtags.is_none() || format.xtags.as_deref() == xtags)
        })
    }

    fn player_time_ms(&self) -> i64 {
        let unfinished = self
            .tracks
            .iter()
            .filter(|track| !track.finished())
            .map(|track| track.stored.end_ms)
            .min();
        unfinished.unwrap_or_else(|| {
            self.tracks
                .iter()
                .map(|track| track.stored.end_ms)
                .max()
                .unwrap_or(0)
        })
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Session")
            .field("tracks", &self.tracks)
            .field("arriving", &self.arriving.len())
            .field("backoff_ms", &self.backoff_ms)
            .finish_non_exhaustive()
    }
}

/// The formats a captured request names, to tell which video it plays.
///
/// # Errors
///
/// Fails when `captured` is not a SABR request.
pub fn requested_formats(captured: &[u8]) -> Result<Vec<FormatId>, DecodeError> {
    let request = VideoPlaybackAbrRequest::decode(captured)?;
    let mut formats = request.selected_video_format_ids;
    formats.extend(request.selected_audio_format_ids);
    formats.extend(request.initialization_format_ids);
    formats.extend(
        request
            .buffered_ranges
            .into_iter()
            .map(|range| range.format_id),
    );
    Ok(formats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::StreamerContext;
    use crate::ump::{UmpReader, write_part};

    fn format(itag: i32) -> FormatId {
        FormatId {
            itag: Some(itag),
            last_modified: Some(1_700_000_000_000_000 + u64::try_from(itag).unwrap()),
            xtags: None,
        }
    }

    fn captured() -> Vec<u8> {
        VideoPlaybackAbrRequest {
            client_abr_state: Some(ClientAbrState {
                bandwidth_estimate: Some(5_000_000),
                ..Default::default()
            }),
            video_playback_ustreamer_config: Some(vec![1, 2, 3]),
            streamer_context: Some(StreamerContext {
                po_token: Some(vec![9; 8]),
                playback_cookie: Some(b"first".to_vec()),
                ..Default::default()
            }),
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn session(stored: [Position; 2]) -> Session {
        Session::new(&captured(), format(137), format(140), stored).unwrap()
    }

    fn header(id: u32, itag: i32, segment: Option<i32>, start_ms: i64) -> Vec<u8> {
        MediaHeader {
            header_id: Some(id),
            itag: Some(itag),
            lmt: format(itag).last_modified,
            is_initialization_segment: Some(segment.is_none()),
            segment_num: segment,
            start_ms: Some(start_ms),
            duration_ms: Some(5000),
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn metadata(itag: i32, end_segment: i64) -> Vec<u8> {
        FormatInitializationMetadata {
            format_id: Some(format(itag)),
            end_segment_num: Some(end_segment),
            end_time_ms: Some(end_segment * 5000),
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn segment(stream: &mut Vec<u8>, id: u8, itag: i32, number: Option<i32>, bytes: &[u8]) {
        let start = i64::from(number.unwrap_or(1) - 1) * 5000;
        write_part(
            PartType::MEDIA_HEADER,
            &header(id.into(), itag, number, start),
            stream,
        )
        .unwrap();
        let mut media = vec![id];
        media.extend_from_slice(bytes);
        write_part(PartType::MEDIA, &media, stream).unwrap();
        write_part(PartType::MEDIA_END, &[id], stream).unwrap();
    }

    /// Feeds a response and returns the bytes each track would store.
    fn run(session: &mut Session, stream: &[u8]) -> [Vec<u8>; 2] {
        let mut reader = UmpReader::new();
        reader.push(stream);
        let mut stored = [Vec::new(), Vec::new()];
        let mut arriving: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
        while let Some(part) = reader.next_part().unwrap() {
            match session.handle(&part).unwrap() {
                Some(Event::Data { track, bytes }) => arriving[track.index()].extend(bytes),
                Some(Event::SegmentEnd { track }) => {
                    let bytes = std::mem::take(&mut arriving[track.index()]);
                    stored[track.index()].extend(bytes);
                }
                _ => {}
            }
        }
        stored
    }

    #[test]
    fn segments_are_stored_in_order_until_both_tracks_end() {
        let mut session = session([Position::default(); 2]);
        let mut stream = Vec::new();
        write_part(
            PartType::FORMAT_INITIALIZATION_METADATA,
            &metadata(137, 2),
            &mut stream,
        )
        .unwrap();
        write_part(
            PartType::FORMAT_INITIALIZATION_METADATA,
            &metadata(140, 1),
            &mut stream,
        )
        .unwrap();
        segment(&mut stream, 0, 137, None, b"vi");
        segment(&mut stream, 1, 140, None, b"ai");
        segment(&mut stream, 2, 137, Some(1), b"v1");
        segment(&mut stream, 3, 140, Some(1), b"a1");
        segment(&mut stream, 4, 137, Some(2), b"v2");

        let stored = run(&mut session, &stream);

        assert_eq!(stored, [b"viv1v2".to_vec(), b"aia1".to_vec()]);
        assert!(session.is_finished());
        assert_eq!(
            session.position(Track::Video),
            Position {
                initialized: true,
                segment: 2,
                end_ms: 10_000
            }
        );
    }

    #[test]
    fn repeated_and_skipped_segments_are_not_stored() {
        let mut session = session([
            Position {
                initialized: true,
                segment: 1,
                end_ms: 5000,
            },
            Position::default(),
        ]);
        let mut stream = Vec::new();
        segment(&mut stream, 0, 137, None, b"again");
        segment(&mut stream, 1, 137, Some(1), b"old");
        segment(&mut stream, 2, 137, Some(3), b"gap");
        segment(&mut stream, 3, 140, Some(1), b"no-init");
        segment(&mut stream, 4, 137, Some(2), b"v2");

        let stored = run(&mut session, &stream);

        assert_eq!(stored, [b"v2".to_vec(), Vec::new()]);
    }

    #[test]
    fn a_resumed_session_names_what_it_stored() {
        let session = session([
            Position {
                initialized: true,
                segment: 4,
                end_ms: 20_000,
            },
            Position {
                initialized: true,
                segment: 2,
                end_ms: 19_000,
            },
        ]);

        let request = VideoPlaybackAbrRequest::decode(session.request_body().as_slice()).unwrap();

        assert_eq!(request.selected_video_format_ids, [format(137)]);
        assert_eq!(request.selected_audio_format_ids, [format(140)]);
        assert!(request.initialization_format_ids.is_empty());
        let ranges: Vec<_> = request
            .buffered_ranges
            .iter()
            .map(|range| {
                (
                    range.format_id.itag,
                    range.end_segment_index,
                    range.duration_ms,
                )
            })
            .collect();
        assert_eq!(ranges, [(Some(137), 4, 20_000), (Some(140), 2, 19_000)]);
        let state = request.client_abr_state.unwrap();
        assert_eq!(state.player_time_ms, Some(19_000));
        assert_eq!(state.bandwidth_estimate, Some(5_000_000));
        assert_eq!(request.streamer_context.unwrap().po_token, Some(vec![9; 8]));
    }

    #[test]
    fn the_server_policy_carries_into_the_next_request() {
        let mut session = session([Position::default(); 2]);
        let mut stream = Vec::new();
        let policy = NextRequestPolicy {
            backoff_time_ms: Some(1500),
            playback_cookie: Some(b"second".to_vec()),
            ..Default::default()
        };
        write_part(
            PartType::NEXT_REQUEST_POLICY,
            &policy.encode_to_vec(),
            &mut stream,
        )
        .unwrap();
        let update = SabrContextUpdate {
            kind: Some(5),
            value: Some(vec![7]),
            ..Default::default()
        };
        write_part(
            PartType::SABR_CONTEXT_UPDATE,
            &update.encode_to_vec(),
            &mut stream,
        )
        .unwrap();

        run(&mut session, &stream);
        let request = VideoPlaybackAbrRequest::decode(session.request_body().as_slice()).unwrap();
        let context = request.streamer_context.unwrap();

        assert_eq!(session.backoff_ms(), 1500);
        assert_eq!(context.playback_cookie, Some(b"second".to_vec()));
        assert_eq!(context.sabr_contexts.len(), 1);
    }

    #[test]
    fn an_abandoned_segment_is_asked_for_again() {
        let mut session = session([
            Position {
                initialized: true,
                segment: 1,
                end_ms: 5000,
            },
            Position::default(),
        ]);
        let mut stream = Vec::new();
        write_part(
            PartType::MEDIA_HEADER,
            &header(0, 137, Some(2), 5000),
            &mut stream,
        )
        .unwrap();
        run(&mut session, &stream);

        session.abandon_arriving();
        let mut stream = Vec::new();
        segment(&mut stream, 1, 137, Some(2), b"v2");

        assert_eq!(run(&mut session, &stream)[0], b"v2");
    }

    #[test]
    fn the_formats_a_captured_request_names_are_read() {
        let request = VideoPlaybackAbrRequest {
            selected_video_format_ids: vec![format(137)],
            selected_audio_format_ids: vec![format(140)],
            ..Default::default()
        };

        let formats = requested_formats(&request.encode_to_vec()).unwrap();

        assert_eq!(formats, [format(137), format(140)]);
    }
}
