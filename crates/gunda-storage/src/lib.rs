//! SQLite persistence adapter for Gunda.

mod captures;
mod credentials;
mod http_resume;
mod path_codec;
mod queue;
mod repository;
mod runtime_lease;
mod settings;
mod stream_resume;

pub use captures::{SqliteCaptureStore, StoredCapture};
pub use credentials::{
    CREDENTIAL_NONCE_BYTES, MAX_SEALED_CREDENTIAL_BYTES, SealedCredentials, SqliteCredentialStore,
};
pub use http_resume::SqliteHttpResumeStore;
pub use queue::SqliteQueueStore;
pub use repository::SqliteDownloadRepository;
pub use runtime_lease::RuntimeLease;
pub use settings::SqliteSettingsStore;
pub use stream_resume::SqliteStreamResumeStore;
