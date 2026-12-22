//! Daemon preferences that outlive a restart.

use gunda_core::application::{RepositoryError, RepositoryErrorKind};
use sqlx::SqlitePool;

#[derive(Clone)]
pub struct SqliteSettingsStore {
    pool: SqlitePool,
}

impl SqliteSettingsStore {
    pub(crate) const fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// The stored limit, or `None` before one was chosen.
    pub async fn max_concurrent_downloads(&self) -> Result<Option<u8>, RepositoryError> {
        let limit: Option<i64> =
            sqlx::query_scalar("SELECT max_concurrent_downloads FROM settings WHERE id = 1")
                .fetch_optional(&self.pool)
                .await
                .map_err(|_| internal_error("could not load settings"))?;

        limit
            .map(|limit| {
                u8::try_from(limit).map_err(|_| {
                    RepositoryError::new(
                        RepositoryErrorKind::InvalidData,
                        "stored download limit is out of range",
                    )
                })
            })
            .transpose()
    }

    /// # Errors
    ///
    /// Fails with `ConstraintViolation` when `limit` is outside 1 to 10.
    pub async fn set_max_concurrent_downloads(&self, limit: u8) -> Result<(), RepositoryError> {
        if !(1..=10).contains(&limit) {
            return Err(RepositoryError::new(
                RepositoryErrorKind::ConstraintViolation,
                "the download limit must be between 1 and 10",
            ));
        }
        sqlx::query(
            r#"
            INSERT INTO settings (id, max_concurrent_downloads)
            VALUES (1, $1)
            ON CONFLICT(id) DO UPDATE SET
                max_concurrent_downloads = excluded.max_concurrent_downloads
            "#,
        )
        .bind(i64::from(limit))
        .execute(&self.pool)
        .await
        .map_err(|_| internal_error("could not save settings"))?;
        Ok(())
    }
}

fn internal_error(message: &'static str) -> RepositoryError {
    RepositoryError::new(RepositoryErrorKind::Internal, message)
}

#[cfg(test)]
mod tests {
    use gunda_core::application::RepositoryErrorKind;

    use crate::SqliteDownloadRepository;

    #[tokio::test]
    async fn a_chosen_download_limit_is_kept() {
        let repository = SqliteDownloadRepository::open_in_memory().await.unwrap();
        let settings = repository.settings_store();
        assert_eq!(settings.max_concurrent_downloads().await.unwrap(), None);

        settings.set_max_concurrent_downloads(5).await.unwrap();
        settings.set_max_concurrent_downloads(7).await.unwrap();

        assert_eq!(settings.max_concurrent_downloads().await.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn a_download_limit_outside_the_range_is_refused() {
        let repository = SqliteDownloadRepository::open_in_memory().await.unwrap();
        let settings = repository.settings_store();

        for limit in [0, 11] {
            let error = settings
                .set_max_concurrent_downloads(limit)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), RepositoryErrorKind::ConstraintViolation);
        }
        assert_eq!(settings.max_concurrent_downloads().await.unwrap(), None);
    }
}
