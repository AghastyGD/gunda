//! SQLite persistence adapter for Gunda.

mod credentials;
mod http_resume;
mod path_codec;
mod repository;
mod runtime_lease;
mod stream_resume;

pub use credentials::{
    CREDENTIAL_NONCE_BYTES, MAX_SEALED_CREDENTIAL_BYTES, SealedCredentials, SqliteCredentialStore,
};
pub use http_resume::SqliteHttpResumeStore;
pub use repository::SqliteDownloadRepository;
pub use runtime_lease::RuntimeLease;
pub use stream_resume::SqliteStreamResumeStore;
