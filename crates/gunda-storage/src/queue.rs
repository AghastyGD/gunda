//! The order in which waiting downloads start.

use gunda_core::application::{RepositoryError, RepositoryErrorKind};
use gunda_core::download::DownloadId;
use sqlx::{Row, SqlitePool};

#[derive(Clone)]
pub struct SqliteQueueStore {
    pool: SqlitePool,
}

impl SqliteQueueStore {
    pub(crate) const fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Every download's position, lowest first.
    pub async fn positions(&self) -> Result<Vec<(DownloadId, i64)>, RepositoryError> {
        let rows =
            sqlx::query("SELECT id, queue_position FROM downloads ORDER BY queue_position, id")
                .fetch_all(&self.pool)
                .await
                .map_err(|_| internal_error("could not load the download queue"))?;

        rows.iter()
            .map(|row| {
                let id: i64 = row
                    .try_get("id")
                    .map_err(|_| invalid_data("stored download id has invalid column data"))?;
                let position: i64 = row
                    .try_get("queue_position")
                    .map_err(|_| invalid_data("stored queue position has invalid column data"))?;
                let id = DownloadId::new(id)
                    .map_err(|_| invalid_data("stored download id is invalid"))?;
                Ok((id, position))
            })
            .collect()
    }

    /// Stores new positions together; a missing download fails the whole change.
    pub async fn set_positions(
        &self,
        positions: &[(DownloadId, i64)],
    ) -> Result<(), RepositoryError> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|_| internal_error("could not start a queue change"))?;

        for (id, position) in positions {
            let updated = sqlx::query("UPDATE downloads SET queue_position = $1 WHERE id = $2")
                .bind(position)
                .bind(id.value())
                .execute(&mut *transaction)
                .await
                .map_err(|_| internal_error("could not store a queue position"))?;
            if updated.rows_affected() == 0 {
                return Err(RepositoryError::new(
                    RepositoryErrorKind::NotFound,
                    "the download to move does not exist",
                ));
            }
        }

        transaction
            .commit()
            .await
            .map_err(|_| internal_error("could not commit a queue change"))
    }
}

fn internal_error(message: &'static str) -> RepositoryError {
    RepositoryError::new(RepositoryErrorKind::Internal, message)
}

fn invalid_data(message: &'static str) -> RepositoryError {
    RepositoryError::new(RepositoryErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gunda_core::application::{DownloadRepository, RepositoryErrorKind};
    use gunda_core::download::{
        DownloadDestination, DownloadId, DownloadOrigin, FileConflictPolicy, NewDownload,
        RequestContext,
    };
    use time::OffsetDateTime;
    use url::Url;

    use crate::SqliteDownloadRepository;

    fn download() -> NewDownload {
        NewDownload::new(
            RequestContext::new(
                Url::parse("https://example.com/file.iso").unwrap(),
                Vec::new(),
            ),
            DownloadDestination::new(PathBuf::from("downloads"), None, FileConflictPolicy::Rename),
            DownloadOrigin::Desktop,
        )
    }

    #[tokio::test]
    async fn a_new_download_joins_the_end_of_the_queue() {
        let repository = SqliteDownloadRepository::open_in_memory().await.unwrap();
        let queue = repository.queue_store();
        let first = repository
            .create(download(), OffsetDateTime::now_utc())
            .await
            .unwrap();
        queue.set_positions(&[(first.id(), 40)]).await.unwrap();

        let second = repository
            .create(download(), OffsetDateTime::now_utc())
            .await
            .unwrap();

        assert_eq!(
            queue.positions().await.unwrap(),
            [(first.id(), 40), (second.id(), 41)]
        );
    }

    #[tokio::test]
    async fn moving_a_missing_download_changes_nothing() {
        let repository = SqliteDownloadRepository::open_in_memory().await.unwrap();
        let queue = repository.queue_store();
        let job = repository
            .create(download(), OffsetDateTime::now_utc())
            .await
            .unwrap();

        let error = queue
            .set_positions(&[(job.id(), -5), (DownloadId::new(999).unwrap(), 1)])
            .await
            .unwrap_err();

        assert_eq!(error.kind(), RepositoryErrorKind::NotFound);
        assert_eq!(queue.positions().await.unwrap(), [(job.id(), 1)]);
    }
}
