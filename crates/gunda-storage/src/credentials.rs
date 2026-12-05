//! Sealed request credentials for unfinished downloads.

use gunda_core::application::{RepositoryError, RepositoryErrorKind};
use gunda_core::download::DownloadId;
use sqlx::{Row, SqlitePool};

pub const CREDENTIAL_NONCE_BYTES: usize = 12;

pub const MAX_SEALED_CREDENTIAL_BYTES: usize = 64 * 1024 + 16;

/// Credentials encrypted by the caller. This crate never sees the plaintext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedCredentials {
    nonce: [u8; CREDENTIAL_NONCE_BYTES],
    sealed: Vec<u8>,
}

impl SealedCredentials {
    pub fn new(
        nonce: [u8; CREDENTIAL_NONCE_BYTES],
        sealed: Vec<u8>,
    ) -> Result<Self, RepositoryError> {
        if !(16..=MAX_SEALED_CREDENTIAL_BYTES).contains(&sealed.len()) {
            return Err(invalid_data("sealed credentials have an invalid length"));
        }
        Ok(Self { nonce, sealed })
    }

    #[must_use]
    pub const fn nonce(&self) -> &[u8; CREDENTIAL_NONCE_BYTES] {
        &self.nonce
    }

    #[must_use]
    pub fn sealed(&self) -> &[u8] {
        &self.sealed
    }
}

#[derive(Clone)]
pub struct SqliteCredentialStore {
    pool: SqlitePool,
}

impl SqliteCredentialStore {
    pub(crate) const fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn save(
        &self,
        id: DownloadId,
        credentials: &SealedCredentials,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            r#"
            INSERT INTO download_credentials (download_id, nonce, sealed)
            VALUES ($1, $2, $3)
            ON CONFLICT(download_id) DO UPDATE SET
                nonce = excluded.nonce,
                sealed = excluded.sealed
            "#,
        )
        .bind(id.value())
        .bind(&credentials.nonce[..])
        .bind(credentials.sealed.as_slice())
        .execute(&self.pool)
        .await
        .map_err(|_| internal_error("could not save download credentials"))?;
        Ok(())
    }

    pub async fn find(&self, id: DownloadId) -> Result<Option<SealedCredentials>, RepositoryError> {
        let Some(row) = sqlx::query(
            r#"
            SELECT nonce, sealed
            FROM download_credentials
            WHERE download_id = $1
            "#,
        )
        .bind(id.value())
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| internal_error("could not load download credentials"))?
        else {
            return Ok(None);
        };

        let nonce: Vec<u8> = row
            .try_get("nonce")
            .map_err(|_| invalid_data("stored credential nonce has invalid column data"))?;
        let nonce = <[u8; CREDENTIAL_NONCE_BYTES]>::try_from(nonce.as_slice())
            .map_err(|_| invalid_data("stored credential nonce has an invalid length"))?;
        let sealed: Vec<u8> = row
            .try_get("sealed")
            .map_err(|_| invalid_data("stored credentials have invalid column data"))?;

        SealedCredentials::new(nonce, sealed).map(Some)
    }

    pub async fn ids(&self) -> Result<Vec<DownloadId>, RepositoryError> {
        let rows = sqlx::query("SELECT download_id FROM download_credentials ORDER BY download_id")
            .fetch_all(&self.pool)
            .await
            .map_err(|_| internal_error("could not list download credentials"))?;

        rows.iter()
            .map(|row| {
                let id: i64 = row
                    .try_get("download_id")
                    .map_err(|_| invalid_data("stored credential id has invalid column data"))?;
                DownloadId::new(id).map_err(|_| invalid_data("stored credential id is invalid"))
            })
            .collect()
    }

    pub async fn delete(&self, id: DownloadId) -> Result<(), RepositoryError> {
        sqlx::query("DELETE FROM download_credentials WHERE download_id = $1")
            .bind(id.value())
            .execute(&self.pool)
            .await
            .map_err(|_| internal_error("could not delete download credentials"))?;
        Ok(())
    }
}

fn internal_error(message: &'static str) -> RepositoryError {
    RepositoryError::new(RepositoryErrorKind::Internal, message)
}

fn invalid_data(message: &'static str) -> RepositoryError {
    RepositoryError::new(RepositoryErrorKind::InvalidData, message)
}
