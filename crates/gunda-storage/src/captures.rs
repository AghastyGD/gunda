//! Browser captures kept across daemon restarts.

use gunda_core::application::{RepositoryError, RepositoryErrorKind};
use sqlx::{Row, SqlitePool};

use crate::credentials::{CREDENTIAL_NONCE_BYTES, SealedCredentials};

/// One saved capture. The record is opaque to this crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCapture {
    pub id: u64,
    pub record: String,
    pub credentials: Option<SealedCredentials>,
}

#[derive(Clone)]
pub struct SqliteCaptureStore {
    pool: SqlitePool,
}

impl SqliteCaptureStore {
    pub(crate) const fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn save(&self, capture: &StoredCapture) -> Result<(), RepositoryError> {
        let (nonce, sealed) = capture
            .credentials
            .as_ref()
            .map(|credentials| (&credentials.nonce()[..], credentials.sealed()))
            .unzip();
        sqlx::query(
            r#"
            INSERT INTO captures (id, record, nonce, sealed)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT(id) DO UPDATE SET
                record = excluded.record,
                nonce = excluded.nonce,
                sealed = excluded.sealed
            "#,
        )
        .bind(capture_id(capture.id)?)
        .bind(&capture.record)
        .bind(nonce)
        .bind(sealed)
        .execute(&self.pool)
        .await
        .map_err(|_| internal_error("could not save a capture"))?;
        Ok(())
    }

    pub async fn all(&self) -> Result<Vec<StoredCapture>, RepositoryError> {
        let rows = sqlx::query("SELECT id, record, nonce, sealed FROM captures ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map_err(|_| internal_error("could not load captures"))?;

        rows.iter()
            .map(|row| {
                let id: i64 = row
                    .try_get("id")
                    .map_err(|_| invalid_data("stored capture id has invalid column data"))?;
                let record: String = row
                    .try_get("record")
                    .map_err(|_| invalid_data("stored capture has invalid column data"))?;
                let nonce: Option<Vec<u8>> = row
                    .try_get("nonce")
                    .map_err(|_| invalid_data("stored capture nonce has invalid column data"))?;
                let sealed: Option<Vec<u8>> = row.try_get("sealed").map_err(|_| {
                    invalid_data("stored capture credentials have invalid column data")
                })?;
                let credentials = match (nonce, sealed) {
                    (Some(nonce), Some(sealed)) => {
                        let nonce = <[u8; CREDENTIAL_NONCE_BYTES]>::try_from(nonce.as_slice())
                            .map_err(|_| {
                                invalid_data("stored capture nonce has an invalid length")
                            })?;
                        Some(SealedCredentials::new(nonce, sealed)?)
                    }
                    _ => None,
                };

                Ok(StoredCapture {
                    id: u64::try_from(id)
                        .map_err(|_| invalid_data("stored capture id is invalid"))?,
                    record,
                    credentials,
                })
            })
            .collect()
    }

    pub async fn delete(&self, id: u64) -> Result<(), RepositoryError> {
        sqlx::query("DELETE FROM captures WHERE id = $1")
            .bind(capture_id(id)?)
            .execute(&self.pool)
            .await
            .map_err(|_| internal_error("could not delete a capture"))?;
        Ok(())
    }
}

fn capture_id(id: u64) -> Result<i64, RepositoryError> {
    i64::try_from(id).map_err(|_| invalid_data("capture id is out of range"))
}

fn internal_error(message: &'static str) -> RepositoryError {
    RepositoryError::new(RepositoryErrorKind::Internal, message)
}

fn invalid_data(message: &'static str) -> RepositoryError {
    RepositoryError::new(RepositoryErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use crate::{SealedCredentials, SqliteDownloadRepository};

    use super::StoredCapture;

    #[tokio::test]
    async fn saved_captures_are_listed_after_reopening_the_database() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("gunda.sqlite3");
        let store = SqliteDownloadRepository::open(&path)
            .await
            .expect("repository opens")
            .capture_store();
        let sealed = StoredCapture {
            id: 3,
            record: String::from("{\"url\":\"https://cdn.example/a.mp4\"}"),
            credentials: Some(SealedCredentials::new([1; 12], vec![2; 32]).expect("valid record")),
        };
        let plain = StoredCapture {
            id: 4,
            record: String::from("{}"),
            credentials: None,
        };
        store.save(&sealed).await.expect("saves");
        store.save(&plain).await.expect("saves");
        store.delete(4).await.expect("deletes");

        let reopened = SqliteDownloadRepository::open(&path)
            .await
            .expect("repository reopens")
            .capture_store();
        assert_eq!(reopened.all().await.expect("loads"), [sealed]);
    }

    #[tokio::test]
    async fn an_id_beyond_the_sqlite_range_is_refused() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let store = SqliteDownloadRepository::open(directory.path().join("gunda.sqlite3"))
            .await
            .expect("repository opens")
            .capture_store();

        let capture = StoredCapture {
            id: u64::MAX,
            record: String::from("{}"),
            credentials: None,
        };
        assert!(store.save(&capture).await.is_err());
    }
}
