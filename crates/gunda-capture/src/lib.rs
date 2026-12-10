//! Browser media capture for Gunda: the loopback listener the extension
//! reports to, its pairing token, and the catalog of what was captured.
//!
//! ```no_run
//! use gunda_capture::{CaptureServer, load_or_create_token, token_path};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let token = load_or_create_token(&token_path(std::path::Path::new(".")))?;
//! let (server, mut handle) = CaptureServer::bind(token).await?;
//!
//! tokio::spawn(server.run());
//!
//! // What the user pastes into the extension.
//! println!("{} with token {}", handle.endpoint(), handle.token().as_str());
//!
//! while handle.changed().await.is_ok() {
//!     for candidate in handle.view().candidates() {
//!         println!("{}", candidate.url());
//!     }
//! }
//! # Ok(())
//! # }
//! ```

mod candidate;
mod error;
mod extractor;
mod pairing;
mod protocol;
mod server;
#[cfg(any(test, feature = "test-client"))]
pub mod test_client;
mod websocket;

pub use candidate::{
    Candidate, CandidateId, Catalog, DEFAULT_CAPACITY, RETENTION, Recorded, Report, SavedCandidate,
};
pub use error::CaptureError;
pub use extractor::{ExtractedPresentation, MediaVariant, StreamFormat, extract};
pub use pairing::{
    PairingToken, endpoint_path, load_endpoint, load_or_create_token, load_token, save_endpoint,
    save_token, token_path,
};
pub use protocol::{
    CaptureDownloadStatus, CapturedHeader, ClientMessage, FEATURE_PLAYBACK_SESSION, MediaFormat,
    PROTOCOL_VERSION, Refusal, ServerMessage, SiteHeaders, encode_server_message,
    parse_client_message,
};
pub use server::{
    CaptureEvent, CaptureHandle, CaptureServer, CatalogView, DEFAULT_PATH, FormatsResponse,
};
pub use websocket::{MAX_MESSAGE_BYTES, WebSocketError};
