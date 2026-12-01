//! SABR messages

use std::fmt;

use prost::Message;

#[derive(Clone, PartialEq, Eq, Hash, Message)]
pub struct FormatId {
    #[prost(int32, optional, tag = "1")]
    pub itag: Option<i32>,
    #[prost(uint64, optional, tag = "2")]
    pub last_modified: Option<u64>,
    #[prost(string, optional, tag = "3")]
    pub xtags: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct TimeRange {
    #[prost(int64, optional, tag = "1")]
    pub start_ticks: Option<i64>,
    #[prost(int64, optional, tag = "2")]
    pub duration_ticks: Option<i64>,
    #[prost(int32, optional, tag = "3")]
    pub timescale: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct BufferedRange {
    #[prost(message, required, tag = "1")]
    pub format_id: FormatId,
    #[prost(int64, required, tag = "2")]
    pub start_time_ms: i64,
    #[prost(int64, required, tag = "3")]
    pub duration_ms: i64,
    #[prost(int32, required, tag = "4")]
    pub start_segment_index: i32,
    #[prost(int32, required, tag = "5")]
    pub end_segment_index: i32,
    #[prost(message, optional, tag = "6")]
    pub time_range: Option<TimeRange>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ClientAbrState {
    #[prost(int64, optional, tag = "13")]
    pub time_since_last_manual_format_selection_ms: Option<i64>,
    #[prost(int32, optional, tag = "16")]
    pub last_manual_selected_resolution: Option<i32>,
    #[prost(int32, optional, tag = "21")]
    pub sticky_resolution: Option<i32>,
    #[prost(bool, optional, tag = "22")]
    pub client_viewport_is_flexible: Option<bool>,
    #[prost(int64, optional, tag = "23")]
    pub bandwidth_estimate: Option<i64>,
    #[prost(int64, optional, tag = "28")]
    pub player_time_ms: Option<i64>,
    #[prost(int64, optional, tag = "29")]
    pub time_since_last_seek: Option<i64>,
    #[prost(int32, optional, tag = "34")]
    pub visibility: Option<i32>,
    #[prost(int64, optional, tag = "36")]
    pub elapsed_wall_time_ms: Option<i64>,
    #[prost(int64, optional, tag = "39")]
    pub time_since_last_action_ms: Option<i64>,
    #[prost(int32, optional, tag = "40")]
    pub enabled_track_types_bitfield: Option<i32>,
    #[prost(bool, optional, tag = "46")]
    pub drc_enabled: Option<bool>,
    #[prost(string, optional, tag = "69")]
    pub audio_track_id: Option<String>,
    #[prost(bool, optional, tag = "71")]
    pub enable_sabr_host_fallback: Option<bool>,
    #[prost(bool, optional, tag = "85")]
    pub supports_change_type: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ClientInfo {
    #[prost(string, optional, tag = "1")]
    pub hl: Option<String>,
    #[prost(string, optional, tag = "12")]
    pub device_make: Option<String>,
    #[prost(string, optional, tag = "13")]
    pub device_model: Option<String>,
    #[prost(int32, optional, tag = "16")]
    pub client_name: Option<i32>,
    #[prost(string, optional, tag = "17")]
    pub client_version: Option<String>,
    #[prost(string, optional, tag = "18")]
    pub os_name: Option<String>,
    #[prost(string, optional, tag = "19")]
    pub os_version: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SabrContext {
    #[prost(int32, optional, tag = "1")]
    pub kind: Option<i32>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub value: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct StreamerContext {
    #[prost(message, optional, tag = "1")]
    pub client_info: Option<ClientInfo>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub po_token: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "3")]
    pub playback_cookie: Option<Vec<u8>>,
    #[prost(message, repeated, tag = "5")]
    pub sabr_contexts: Vec<SabrContext>,
    #[prost(int32, repeated, packed = "false", tag = "6")]
    pub unsent_sabr_contexts: Vec<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct VideoPlaybackAbrRequest {
    #[prost(message, optional, tag = "1")]
    pub client_abr_state: Option<ClientAbrState>,
    #[prost(message, repeated, tag = "2")]
    pub initialization_format_ids: Vec<FormatId>,
    #[prost(message, repeated, tag = "3")]
    pub buffered_ranges: Vec<BufferedRange>,
    #[prost(bytes = "vec", optional, tag = "5")]
    pub video_playback_ustreamer_config: Option<Vec<u8>>,
    #[prost(message, repeated, tag = "16")]
    pub selected_audio_format_ids: Vec<FormatId>,
    #[prost(message, repeated, tag = "17")]
    pub selected_video_format_ids: Vec<FormatId>,
    #[prost(message, optional, tag = "19")]
    pub streamer_context: Option<StreamerContext>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MediaHeader {
    #[prost(uint32, optional, tag = "1")]
    pub header_id: Option<u32>,
    #[prost(string, optional, tag = "2")]
    pub video_id: Option<String>,
    #[prost(int32, optional, tag = "3")]
    pub itag: Option<i32>,
    #[prost(uint64, optional, tag = "4")]
    pub lmt: Option<u64>,
    #[prost(string, optional, tag = "5")]
    pub xtags: Option<String>,
    #[prost(int64, optional, tag = "6")]
    pub segment_byte_range_start: Option<i64>,
    #[prost(int32, optional, tag = "7")]
    pub compression_type: Option<i32>,
    #[prost(bool, optional, tag = "8")]
    pub is_initialization_segment: Option<bool>,
    #[prost(int32, optional, tag = "9")]
    pub segment_num: Option<i32>,
    #[prost(int64, optional, tag = "10")]
    pub bitrate_bps: Option<i64>,
    #[prost(int64, optional, tag = "11")]
    pub start_ms: Option<i64>,
    #[prost(int64, optional, tag = "12")]
    pub duration_ms: Option<i64>,
    #[prost(message, optional, tag = "13")]
    pub format_id: Option<FormatId>,
    #[prost(int64, optional, tag = "14")]
    pub segment_length_bytes: Option<i64>,
    #[prost(message, optional, tag = "15")]
    pub time_range: Option<TimeRange>,
}

#[derive(Clone, PartialEq, Message)]
pub struct FormatInitializationMetadata {
    #[prost(string, optional, tag = "1")]
    pub video_id: Option<String>,
    #[prost(message, optional, tag = "2")]
    pub format_id: Option<FormatId>,
    #[prost(int64, optional, tag = "3")]
    pub end_time_ms: Option<i64>,
    #[prost(int64, optional, tag = "4")]
    pub end_segment_num: Option<i64>,
    #[prost(string, optional, tag = "5")]
    pub mime_type: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct NextRequestPolicy {
    #[prost(int32, optional, tag = "1")]
    pub target_audio_readahead_ms: Option<i32>,
    #[prost(int32, optional, tag = "2")]
    pub target_video_readahead_ms: Option<i32>,
    #[prost(int32, optional, tag = "4")]
    pub backoff_time_ms: Option<i32>,
    #[prost(bytes = "vec", optional, tag = "7")]
    pub playback_cookie: Option<Vec<u8>>,
    #[prost(string, optional, tag = "8")]
    pub video_id: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SabrRedirect {
    #[prost(string, optional, tag = "1")]
    pub url: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SabrError {
    #[prost(string, optional, tag = "1")]
    pub kind: Option<String>,
    #[prost(int32, optional, tag = "2")]
    pub code: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct StreamProtectionStatus {
    /// 1 is OK, 2 is pending a PO token, 3 is rejected.
    #[prost(int32, optional, tag = "1")]
    pub status: Option<i32>,
    #[prost(int32, optional, tag = "2")]
    pub max_retries: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SabrContextUpdate {
    #[prost(int32, optional, tag = "1")]
    pub kind: Option<i32>,
    #[prost(int32, optional, tag = "2")]
    pub scope: Option<i32>,
    #[prost(bytes = "vec", optional, tag = "3")]
    pub value: Option<Vec<u8>>,
    #[prost(bool, optional, tag = "4")]
    pub send_by_default: Option<bool>,
    #[prost(int32, optional, tag = "5")]
    pub write_policy: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SabrContextSendingPolicy {
    #[prost(int32, repeated, packed = "false", tag = "1")]
    pub start_policy: Vec<i32>,
    #[prost(int32, repeated, packed = "false", tag = "2")]
    pub stop_policy: Vec<i32>,
    #[prost(int32, repeated, packed = "false", tag = "3")]
    pub discard_policy: Vec<i32>,
}

impl fmt::Debug for StreamerContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StreamerContext")
            .field("client_info", &self.client_info)
            .field("po_token", &self.po_token.as_ref().map(|_| "<redacted>"))
            .field(
                "playback_cookie",
                &self.playback_cookie.as_ref().map(|_| "<redacted>"),
            )
            .field("sabr_contexts", &self.sabr_contexts.len())
            .field("unsent_sabr_contexts", &self.unsent_sabr_contexts)
            .finish()
    }
}

impl fmt::Debug for NextRequestPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NextRequestPolicy")
            .field("target_audio_readahead_ms", &self.target_audio_readahead_ms)
            .field("target_video_readahead_ms", &self.target_video_readahead_ms)
            .field("backoff_time_ms", &self.backoff_time_ms)
            .field(
                "playback_cookie",
                &self.playback_cookie.as_ref().map(|_| "<redacted>"),
            )
            .field("video_id", &self.video_id)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_round_trips_through_its_wire_form() {
        let request = VideoPlaybackAbrRequest {
            client_abr_state: Some(ClientAbrState {
                player_time_ms: Some(0),
                enabled_track_types_bitfield: Some(0),
                ..Default::default()
            }),
            selected_video_format_ids: vec![FormatId {
                itag: Some(137),
                last_modified: Some(1_700_000_000_000_000),
                xtags: None,
            }],
            video_playback_ustreamer_config: Some(vec![1, 2, 3]),
            streamer_context: Some(StreamerContext {
                po_token: Some(vec![9; 16]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let decoded = VideoPlaybackAbrRequest::decode(request.encode_to_vec().as_slice()).unwrap();

        assert_eq!(decoded, request);
    }

    #[test]
    fn debug_output_hides_the_po_token() {
        let context = StreamerContext {
            po_token: Some(b"secret-token".to_vec()),
            playback_cookie: Some(b"cookie".to_vec()),
            ..Default::default()
        };

        let debug = format!("{context:?}");

        assert!(!debug.contains("secret"), "{debug}");
        assert!(!debug.contains("99"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }
}
