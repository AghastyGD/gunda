//! HLS and MPEG-DASH downloads for Gunda, planned from the manifest and run
//! through [`gunda_core::application::DownloadExecutor`].

mod container;
mod error;
mod executor;
mod layout;
mod presentation;
mod resume;
mod sabr;
mod selection;
mod ts;
mod xml;

pub mod dash;
pub mod hls;
pub mod mux;
pub mod plan;

pub use container::{Container, SNIFF_BYTES, detect, sniff};
pub use dash::TrackKind;
pub use error::{ManifestError, UnsupportedFeature};
pub use executor::{
    StreamExecutor, StreamPreparedTransfer, StreamRestartResetError, StreamStagedTransfer,
    output_filename,
};
pub use layout::{FragmentedTracks, LAYOUT_BYTES, fragmented_tracks};
pub use mux::{MuxError, mux_mp4};
pub use plan::{
    HlsOutcome, StreamKind, StreamResource, TrackPlan, plan_dash, plan_hls, substitute_template,
};
pub use presentation::{Presentation, PresentationTrack, TrackSize, inspect};
pub use resume::{
    FINGERPRINT_LEN, InvalidStreamResumeState, PlanFingerprint, StreamResumeState,
    StreamResumeStore, TrackCheckpoint,
};
pub use sabr::{
    SESSION_BODY_HEADER, SESSION_URL_HEADER, SabrFormat, is_session_url, sabr_selection,
    selection_formats, session_formats, session_headers,
};

/// Maximum number of segments accepted from one manifest.
pub(crate) const MAX_SEGMENTS: usize = 200_000;
