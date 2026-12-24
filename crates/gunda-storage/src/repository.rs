use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use gunda_core::application::{DownloadRepository, RepositoryError, RepositoryErrorKind};
use gunda_core::download::{
    DownloadDestination, DownloadFailure, DownloadId, DownloadJob, DownloadJobSnapshot,
    DownloadOrigin, DownloadProgress, DownloadState, ExecutionSelection, FailureKind,
    FileConflictPolicy, HeaderSensitivity, NewDownload, RequestContext, RequestHeader,
    ResolvedDestination, ResourceDescriptor, ResourceKind,
};
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteRow};
use sqlx::{ConnectOptions, Row, Sqlite, SqlitePool, Transaction};
use time::OffsetDateTime;
use url::Url;

use crate::path_codec;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// SQLx implementation of Gunda's SQLite repository.
pub struct SqliteDownloadRepository {
    pool: SqlitePool,
}

impl SqliteDownloadRepository {
    /// Opens or creates a database and applies pending migrations.
    #[tracing::instrument(name = "storage.open", level = "debug", skip_all)]
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, RepositoryError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));

        Self::connect(options)
            .await
            .inspect_err(|error| report_storage_error("storage.open", error))
    }

    /// Opens an isolated in-memory database.
    #[tracing::instrument(name = "storage.open_in_memory", level = "debug", skip_all)]
    pub async fn open_in_memory() -> Result<Self, RepositoryError> {
        let options = SqliteConnectOptions::new()
            .in_memory(true)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));

        Self::connect(options)
            .await
            .inspect_err(|error| report_storage_error("storage.open_in_memory", error))
    }

    #[tracing::instrument(name = "storage.connect", level = "debug", skip_all)]
    async fn connect(options: SqliteConnectOptions) -> Result<Self, RepositoryError> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.disable_statement_logging())
            .await
            .map_err(|_| {
                RepositoryError::new(
                    RepositoryErrorKind::Unavailable,
                    "could not open the download database",
                )
            })?;

        apply_migrations(&pool).await?;

        tracing::debug!("download database ready");

        Ok(Self { pool })
    }

    /// Closes the pool after waiting for checked-out connections.
    #[tracing::instrument(name = "storage.close", level = "debug", skip_all)]
    pub async fn close(self) {
        self.pool.close().await;
        tracing::debug!("download database closed");
    }

    #[must_use]
    pub fn http_resume_store(&self) -> crate::SqliteHttpResumeStore {
        crate::SqliteHttpResumeStore::new(self.pool.clone())
    }

    #[must_use]
    pub fn stream_resume_store(&self) -> crate::SqliteStreamResumeStore {
        crate::SqliteStreamResumeStore::new(self.pool.clone())
    }

    #[must_use]
    pub fn credential_store(&self) -> crate::SqliteCredentialStore {
        crate::SqliteCredentialStore::new(self.pool.clone())
    }

    #[must_use]
    pub fn capture_store(&self) -> crate::SqliteCaptureStore {
        crate::SqliteCaptureStore::new(self.pool.clone())
    }

    #[must_use]
    pub fn queue_store(&self) -> crate::SqliteQueueStore {
        crate::SqliteQueueStore::new(self.pool.clone())
    }

    #[must_use]
    pub fn settings_store(&self) -> crate::SqliteSettingsStore {
        crate::SqliteSettingsStore::new(self.pool.clone())
    }
}

impl DownloadRepository for SqliteDownloadRepository {
    #[tracing::instrument(name = "storage.create", level = "debug", skip_all, fields(download_id = tracing::field::Empty))]
    async fn create(
        &self,
        download: NewDownload,
        created_at: OffsetDateTime,
    ) -> Result<DownloadJob, RepositoryError> {
        let result = async {
            ensure_persistable(&download)?;

            let created_at_unix_ms = encode_timestamp(created_at)?;
            let created_at = decode_timestamp(created_at_unix_ms)?;

            let mut transaction = self
                .pool
                .begin()
                .await
                .map_err(|_| internal_error("could not start download creation transaction"))?;

            let id = insert_download(&mut transaction, &download, created_at_unix_ms).await?;

            insert_headers(&mut transaction, id, download.request().headers()).await?;

            transaction
                .commit()
                .await
                .map_err(|_| internal_error("could not commit download creation"))?;

            tracing::Span::current().record("download_id", id.value());
            tracing::debug!("download committed");

            Ok(DownloadJob::new(id, download, created_at))
        }
        .await;

        result.inspect_err(|error| report_storage_error("storage.create", error))
    }

    #[tracing::instrument(name = "storage.find_by_id", level = "debug", skip_all, fields(download_id = id.value()))]
    async fn find_by_id(&self, id: DownloadId) -> Result<Option<DownloadJob>, RepositoryError> {
        let result = async {
            let mut transaction = self
                .pool
                .begin()
                .await
                .map_err(|_| internal_error("could not start download lookup transaction"))?;

            let row = sqlx::query(
                r#"
            SELECT
                id,
                source_url,
                origin,
                source_page_url,
                source_page_title,
                destination_directory,
                preferred_filename,
                conflict_policy,
                state,
                downloaded_bytes,
                total_bytes,
                created_at_unix_ms,
                updated_at_unix_ms,
                resolved_destination_path,
                resource_kind,
                resource_display_name,
                resource_content_type,
                last_failure_kind,
                last_failure_message,
                last_failure_retryable,
                execution_selection,
                companion_url,
                expected_resource_kind
            FROM downloads
            WHERE id = $1
            "#,
            )
            .bind(id.value())
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|_| internal_error("could not load download"))?;

            let job = if let Some(row) = row {
                let stored = StoredDownload::from_row(&row)?;
                let stored_id = stored.download_id()?;
                let headers = load_headers(&mut transaction, stored_id).await?;

                Some(stored.to_job(stored_id, headers)?)
            } else {
                None
            };

            transaction
                .commit()
                .await
                .map_err(|_| internal_error("could not finish download lookup"))?;

            tracing::debug!(found = job.is_some(), "download lookup completed");

            Ok(job)
        }
        .await;

        result.inspect_err(|error| report_storage_error("storage.find_by_id", error))
    }

    #[tracing::instrument(name = "storage.list", level = "debug", skip_all)]
    async fn list(&self) -> Result<Vec<DownloadJob>, RepositoryError> {
        let result = async {
            let mut transaction = self
                .pool
                .begin()
                .await
                .map_err(|_| internal_error("could not start download listing transaction"))?;

            let rows = sqlx::query(
                r#"
            SELECT
                id,
                source_url,
                origin,
                source_page_url,
                source_page_title,
                destination_directory,
                preferred_filename,
                conflict_policy,
                state,
                downloaded_bytes,
                total_bytes,
                created_at_unix_ms,
                updated_at_unix_ms,
                resolved_destination_path,
                resource_kind,
                resource_display_name,
                resource_content_type,
                last_failure_kind,
                last_failure_message,
                last_failure_retryable,
                execution_selection,
                companion_url,
                expected_resource_kind
            FROM downloads
            ORDER BY id
            "#,
            )
            .fetch_all(&mut *transaction)
            .await
            .map_err(|_| internal_error("could not list downloads"))?;

            let mut headers_by_download = load_all_headers(&mut transaction).await?;
            let mut jobs = Vec::with_capacity(rows.len());

            for row in &rows {
                let stored = StoredDownload::from_row(row)?;
                let id = stored.download_id()?;
                let headers = headers_by_download.remove(&id).unwrap_or_default();

                jobs.push(stored.to_job(id, headers)?);
            }

            if !headers_by_download.is_empty() {
                return Err(invalid_data(
                    "stored request headers reference missing downloads",
                ));
            }

            transaction
                .commit()
                .await
                .map_err(|_| internal_error("could not finish download listing"))?;

            tracing::debug!(jobs_loaded = jobs.len(), "downloads loaded");

            Ok(jobs)
        }
        .await;
        result.inspect_err(|error| report_storage_error("storage.list", error))
    }

    #[tracing::instrument(name = "storage.save", level = "debug", skip_all, fields(download_id = job.id().value()))]
    async fn save(&self, job: &DownloadJob) -> Result<DownloadJob, RepositoryError> {
        let result = async {
            let mut snapshot = job.snapshot();

            ensure_persistable(&snapshot.download)?;

            let created_at_unix_ms = encode_timestamp(snapshot.created_at)?;
            let updated_at_unix_ms = encode_timestamp(snapshot.updated_at)?;

            snapshot.created_at = decode_timestamp(created_at_unix_ms)?;
            snapshot.updated_at = decode_timestamp(updated_at_unix_ms)?;

            let downloaded_bytes = encode_byte_count(snapshot.progress.downloaded_bytes())?;

            let total_bytes = snapshot
                .progress
                .total_bytes()
                .map(encode_byte_count)
                .transpose()?;

            let resolved_destination_path = snapshot
                .resolved_destination
                .as_ref()
                .map(|destination| path_codec::encode(destination.final_path()))
                .transpose()?;

            let mut transaction = self
                .pool
                .begin()
                .await
                .map_err(|_| internal_error("could not start download update transaction"))?;

            let row = sqlx::query("SELECT * FROM downloads WHERE id = $1")
                .bind(snapshot.id.value())
                .fetch_optional(&mut *transaction)
                .await
                .map_err(|_| internal_error("could not load download for update"))?
                .ok_or_else(|| {
                    RepositoryError::new(RepositoryErrorKind::NotFound, "download does not exist")
                })?;

            let stored = StoredDownload::from_row(&row)?;
            let stored_id = stored.download_id()?;
            let headers = load_headers(&mut transaction, stored_id).await?;
            let current = stored.to_job(stored_id, headers)?;

            if current.request() != snapshot.download.request()
                || current.origin() != snapshot.download.origin()
                || current.destination() != snapshot.download.destination()
                || current.created_at() != snapshot.created_at
            {
                return Err(RepositoryError::new(
                    RepositoryErrorKind::ConstraintViolation,
                    "download creation metadata cannot be changed",
                ));
            }

            let resource = snapshot.resource.as_ref();
            let failure = snapshot.last_failure.as_ref();

            let updated = sqlx::query(
                r#"
                UPDATE downloads
                SET state = $1,
                    downloaded_bytes = $2,
                    total_bytes = $3,
                    updated_at_unix_ms = $4,
                    resolved_destination_path = $5,
                    resource_kind = $6,
                    resource_display_name = $7,
                    resource_content_type = $8,
                    last_failure_kind = $9,
                    last_failure_message = $10,
                    last_failure_retryable = $11
                WHERE id = $12
                "#,
            )
            .bind(encode_state(snapshot.state))
            .bind(downloaded_bytes)
            .bind(total_bytes)
            .bind(updated_at_unix_ms)
            .bind(resolved_destination_path)
            .bind(resource.map(|resource| encode_resource_kind(resource.kind())))
            .bind(resource.and_then(ResourceDescriptor::display_name))
            .bind(resource.and_then(ResourceDescriptor::content_type))
            .bind(failure.map(|failure| encode_failure_kind(failure.kind())))
            .bind(failure.map(DownloadFailure::message))
            .bind(failure.map(|failure| i64::from(failure.is_retryable())))
            .bind(snapshot.id.value())
            .execute(&mut *transaction)
            .await
            .map_err(|_| internal_error("could not update download"))?;

            if updated.rows_affected() != 1 {
                return Err(internal_error(
                    "download update affected an unexpected number of records",
                ));
            }

            transaction
                .commit()
                .await
                .map_err(|_| internal_error("could not commit download update"))?;

            tracing::debug!(
                state = encode_state(snapshot.state),
                "download update committed"
            );

            Ok(DownloadJob::restore(snapshot))
        }
        .await;

        result.inspect_err(|error| report_storage_error("storage.save", error))
    }
}

struct StoredDownload {
    id: i64,
    source_url: String,
    origin: String,
    source_page_url: Option<String>,
    source_page_title: Option<String>,
    destination_directory: Vec<u8>,
    preferred_filename: Option<String>,
    conflict_policy: String,
    state: String,
    downloaded_bytes: i64,
    total_bytes: Option<i64>,
    created_at_unix_ms: i64,
    updated_at_unix_ms: i64,
    resolved_destination_path: Option<Vec<u8>>,
    resource_kind: Option<String>,
    resource_display_name: Option<String>,
    resource_content_type: Option<String>,
    last_failure_kind: Option<String>,
    last_failure_message: Option<String>,
    last_failure_retryable: Option<i64>,
    execution_selection: Option<String>,
    companion_url: Option<String>,
    expected_resource_kind: Option<String>,
}

impl StoredDownload {
    fn from_row(row: &SqliteRow) -> Result<Self, RepositoryError> {
        let decode = || -> Result<Self, sqlx::Error> {
            Ok(Self {
                id: row.try_get("id")?,
                source_url: row.try_get("source_url")?,
                origin: row.try_get("origin")?,
                source_page_url: row.try_get("source_page_url")?,
                source_page_title: row.try_get("source_page_title")?,
                destination_directory: row.try_get("destination_directory")?,
                preferred_filename: row.try_get("preferred_filename")?,
                conflict_policy: row.try_get("conflict_policy")?,
                state: row.try_get("state")?,
                downloaded_bytes: row.try_get("downloaded_bytes")?,
                total_bytes: row.try_get("total_bytes")?,
                created_at_unix_ms: row.try_get("created_at_unix_ms")?,
                updated_at_unix_ms: row.try_get("updated_at_unix_ms")?,
                resolved_destination_path: row.try_get("resolved_destination_path")?,
                resource_kind: row.try_get("resource_kind")?,
                resource_display_name: row.try_get("resource_display_name")?,
                resource_content_type: row.try_get("resource_content_type")?,
                last_failure_kind: row.try_get("last_failure_kind")?,
                last_failure_message: row.try_get("last_failure_message")?,
                last_failure_retryable: row.try_get("last_failure_retryable")?,
                execution_selection: row.try_get("execution_selection")?,
                companion_url: row.try_get("companion_url")?,
                expected_resource_kind: row.try_get("expected_resource_kind")?,
            })
        };

        decode().map_err(|_| invalid_data("stored download row has invalid column data"))
    }

    fn to_new_download(&self, headers: Vec<RequestHeader>) -> Result<NewDownload, RepositoryError> {
        let url = Url::parse(&self.source_url)
            .map_err(|_| invalid_data("stored source URL is invalid"))?;

        let origin = decode_origin(
            &self.origin,
            self.source_page_url.as_deref(),
            self.source_page_title.clone(),
        )?;

        let directory = path_codec::decode(&self.destination_directory)?;

        let conflict_policy = decode_conflict_policy(&self.conflict_policy)?;

        let selection = self
            .execution_selection
            .as_deref()
            .map(ExecutionSelection::new)
            .transpose()
            .map_err(|_| invalid_data("stored execution selection is invalid"))?;

        let companion = self
            .companion_url
            .as_deref()
            .map(Url::parse)
            .transpose()
            .map_err(|_| invalid_data("stored companion URL is invalid"))?;
        let expected_kind = self
            .expected_resource_kind
            .as_deref()
            .map(decode_resource_kind)
            .transpose()?;

        let mut request = RequestContext::new(url, headers);
        if let Some(selection) = selection {
            request = request.with_selection(selection);
        }
        if let Some(companion) = companion {
            request = request.with_companion(companion);
        }
        if let Some(kind) = expected_kind {
            request = request.with_expected_kind(kind);
        }

        Ok(NewDownload::new(
            request,
            DownloadDestination::new(directory, self.preferred_filename.clone(), conflict_policy),
            origin,
        ))
    }

    fn download_id(&self) -> Result<DownloadId, RepositoryError> {
        DownloadId::new(self.id).map_err(|_| invalid_data("stored donwnload has an invalid ID"))
    }

    fn to_job(
        &self,
        id: DownloadId,
        headers: Vec<RequestHeader>,
    ) -> Result<DownloadJob, RepositoryError> {
        let download = self.to_new_download(headers)?;

        ensure_persistable(&download)
            .map_err(|_| invalid_data("stored request context is not supported"))?;

        let downloaded_bytes = decode_byte_count(self.downloaded_bytes)?;
        let total_bytes = self.total_bytes.map(decode_byte_count).transpose()?;

        let progress = DownloadProgress::new(downloaded_bytes, total_bytes)
            .map_err(|_| invalid_data("stored progress is invalid"))?;

        let resolved_destination = self
            .resolved_destination_path
            .as_deref()
            .map(path_codec::decode)
            .transpose()?
            .map(ResolvedDestination::new);

        Ok(DownloadJob::restore(DownloadJobSnapshot {
            id,
            download,
            resolved_destination,
            resource: self.decode_resource()?,
            state: decode_state(&self.state)?,
            progress,
            last_failure: self.decode_failure()?,
            created_at: decode_timestamp(self.created_at_unix_ms)?,
            updated_at: decode_timestamp(self.updated_at_unix_ms)?,
        }))
    }

    fn decode_resource(&self) -> Result<Option<ResourceDescriptor>, RepositoryError> {
        match self.resource_kind.as_deref() {
            Some(kind) => Ok(Some(ResourceDescriptor::new(
                decode_resource_kind(kind)?,
                self.resource_display_name.clone(),
                self.resource_content_type.clone(),
            ))),
            None if self.resource_display_name.is_none()
                && self.resource_content_type.is_none() =>
            {
                Ok(None)
            }
            None => Err(invalid_data("stored resource metadata is incomplete")),
        }
    }

    fn decode_failure(&self) -> Result<Option<DownloadFailure>, RepositoryError> {
        match (
            self.last_failure_kind.as_deref(),
            self.last_failure_message.as_deref(),
            self.last_failure_retryable,
        ) {
            (None, None, None) => Ok(None),
            (Some(kind), Some(message), Some(retryable @ (0 | 1))) => Ok(Some(
                DownloadFailure::new(decode_failure_kind(kind)?, message, retryable == 1),
            )),
            _ => Err(invalid_data("stored failure metadata is invalid")),
        }
    }
}

#[tracing::instrument(name = "storage.migrate", level = "debug", skip_all)]
async fn apply_migrations(pool: &SqlitePool) -> Result<(), RepositoryError> {
    MIGRATOR
        .run(pool)
        .await
        .map_err(|_| internal_error("could not apply database migrations"))?;

    tracing::debug!("database migrations applied");

    Ok(())
}

fn report_storage_error(operation: &'static str, error: &RepositoryError) {
    tracing::warn!(
        operation,
        error_kind = ?error.kind(),
        "repository operation failed"
    );
}

async fn insert_download(
    transaction: &mut Transaction<'_, Sqlite>,
    download: &NewDownload,
    created_at_unix_ms: i64,
) -> Result<DownloadId, RepositoryError> {
    let (origin, page_url, page_title) = encode_origin(download.origin());

    let destination = download.destination();
    let destination_directory = path_codec::encode(destination.directory())?;

    let result = sqlx::query(
        r#"
        INSERT INTO downloads (
            source_url,
            origin,
            source_page_url,
            source_page_title,
            destination_directory,
            preferred_filename,
            conflict_policy,
            state,
            downloaded_bytes,
            total_bytes,
            created_at_unix_ms,
            updated_at_unix_ms,
            queue_position
        )
        VALUES (
            $1, $2, $3, $4, $5, $6, $7,
            'queued', 0, NULL, $8, $8,
            (SELECT COALESCE(MAX(queue_position), 0) + 1 FROM downloads)
        )
        "#,
    )
    .bind(download.request().url().as_str())
    .bind(origin)
    .bind(page_url)
    .bind(page_title)
    .bind(destination_directory)
    .bind(destination.preferred_filename())
    .bind(encode_conflict_policy(destination.conflict_policy()))
    .bind(created_at_unix_ms)
    .execute(&mut **transaction)
    .await
    .map_err(|_| internal_error("could not insert download record"))?;

    let id = DownloadId::new(result.last_insert_rowid())
        .map_err(|_| invalid_data("database returned an invalid download ID"))?;

    if let Some(selection) = download.request().selection() {
        sqlx::query("UPDATE downloads SET execution_selection = $1 WHERE id = $2")
            .bind(selection.as_str())
            .bind(id.value())
            .execute(&mut **transaction)
            .await
            .map_err(|_| internal_error("could not store the execution selection"))?;
    }

    if let Some(companion) = download.request().companion() {
        sqlx::query("UPDATE downloads SET companion_url = $1 WHERE id = $2")
            .bind(companion.as_str())
            .bind(id.value())
            .execute(&mut **transaction)
            .await
            .map_err(|_| internal_error("could not store the companion URL"))?;
    }

    if let Some(kind) = download.request().expected_kind() {
        sqlx::query("UPDATE downloads SET expected_resource_kind = $1 WHERE id = $2")
            .bind(encode_resource_kind(kind))
            .bind(id.value())
            .execute(&mut **transaction)
            .await
            .map_err(|_| internal_error("could not store the expected resource kind"))?;
    }

    Ok(id)
}

async fn insert_headers(
    transaction: &mut Transaction<'_, Sqlite>,
    id: DownloadId,
    headers: &[RequestHeader],
) -> Result<(), RepositoryError> {
    for (position, header) in headers.iter().enumerate() {
        if header.is_sensitive() {
            return Err(RepositoryError::new(
                RepositoryErrorKind::SensitiveDataUnsupported,
                "sensitive request headers cannot be persisted yet",
            ));
        }

        let position = i64::try_from(position).map_err(|_| {
            RepositoryError::new(
                RepositoryErrorKind::ConstraintViolation,
                "request contains too many headers",
            )
        })?;

        sqlx::query(
            r#"
            INSERT INTO download_headers (
                download_id,
                position,
                name,
                value,
                sensitivity
            )
            VALUES ($1, $2, $3, $4, 'public')
            "#,
        )
        .bind(id.value())
        .bind(position)
        .bind(header.name())
        .bind(header.value())
        .execute(&mut **transaction)
        .await
        .map_err(|_| internal_error("could not insert request header"))?;
    }

    Ok(())
}

async fn load_headers(
    transaction: &mut Transaction<'_, Sqlite>,
    id: DownloadId,
) -> Result<Vec<RequestHeader>, RepositoryError> {
    let rows = sqlx::query(
        r#"
        SELECT name, value, sensitivity
        FROM download_headers
        WHERE download_id = $1
        ORDER BY position
        "#,
    )
    .bind(id.value())
    .fetch_all(&mut **transaction)
    .await
    .map_err(|_| internal_error("could not query request headers"))?;

    rows.iter().map(decode_header).collect()
}

async fn load_all_headers(
    transaction: &mut Transaction<'_, Sqlite>,
) -> Result<BTreeMap<DownloadId, Vec<RequestHeader>>, RepositoryError> {
    let rows = sqlx::query(
        r#"
        SELECT
            download_id,
            name,
            value,
            sensitivity
        FROM download_headers
        ORDER BY download_id, position
        "#,
    )
    .fetch_all(&mut **transaction)
    .await
    .map_err(|_| internal_error("could not query request headers"))?;

    let mut headers_by_download = BTreeMap::new();

    for row in &rows {
        let raw_download_id: i64 = row
            .try_get("download_id")
            .map_err(|_| invalid_data("stored request header has an invalid download ID"))?;

        let download_id = DownloadId::new(raw_download_id)
            .map_err(|_| invalid_data("stored request header has an invalid download ID"))?;

        let header = decode_header(row)?;

        headers_by_download
            .entry(download_id)
            .or_insert_with(Vec::new)
            .push(header);
    }

    Ok(headers_by_download)
}

fn decode_header(row: &SqliteRow) -> Result<RequestHeader, RepositoryError> {
    let name: String = row
        .try_get("name")
        .map_err(|_| invalid_data("stored request header name is invalid"))?;

    let value: String = row
        .try_get("value")
        .map_err(|_| invalid_data("stored request header value is invalid"))?;

    let sensitivity: String = row
        .try_get("sensitivity")
        .map_err(|_| invalid_data("stored request header sensitivity is invalid"))?;

    if sensitivity != "public" {
        return Err(invalid_data(
            "stored request header has unsupported sensitivity",
        ));
    }

    Ok(RequestHeader::new(name, value, HeaderSensitivity::Public))
}

fn ensure_persistable(download: &NewDownload) -> Result<(), RepositoryError> {
    if download.request().has_sensitive_headers() {
        return Err(RepositoryError::new(
            RepositoryErrorKind::SensitiveDataUnsupported,
            "sensitive request headers cannot be persisted yet",
        ));
    }

    Ok(())
}

fn encode_origin(origin: &DownloadOrigin) -> (&'static str, Option<&str>, Option<&str>) {
    match origin {
        DownloadOrigin::Desktop => ("desktop", None, None),
        DownloadOrigin::Cli => ("cli", None, None),
        DownloadOrigin::Browser {
            page_url,
            page_title,
        } => ("browser", Some(page_url.as_str()), page_title.as_deref()),
    }
}

fn decode_origin(
    origin: &str,
    page_url: Option<&str>,
    page_title: Option<String>,
) -> Result<DownloadOrigin, RepositoryError> {
    match origin {
        "desktop" if page_url.is_none() && page_title.is_none() => Ok(DownloadOrigin::Desktop),
        "cli" if page_url.is_none() && page_title.is_none() => Ok(DownloadOrigin::Cli),
        "browser" => {
            let page_url =
                page_url.ok_or_else(|| invalid_data("stored browser origin has no page URL"))?;

            let page_url = Url::parse(page_url)
                .map_err(|_| invalid_data("stored browser page URL is invalid"))?;

            Ok(DownloadOrigin::Browser {
                page_url,
                page_title,
            })
        }
        _ => Err(invalid_data("stored download origin is invalid")),
    }
}

const fn encode_conflict_policy(policy: FileConflictPolicy) -> &'static str {
    match policy {
        FileConflictPolicy::Rename => "rename",
        FileConflictPolicy::Overwrite => "overwrite",
        FileConflictPolicy::Fail => "fail",
    }
}

fn decode_conflict_policy(policy: &str) -> Result<FileConflictPolicy, RepositoryError> {
    match policy {
        "rename" => Ok(FileConflictPolicy::Rename),
        "overwrite" => Ok(FileConflictPolicy::Overwrite),
        "fail" => Ok(FileConflictPolicy::Fail),
        _ => Err(invalid_data("stored conflict policy is invalid")),
    }
}

fn encode_timestamp(timestamp: OffsetDateTime) -> Result<i64, RepositoryError> {
    let milliseconds = timestamp.unix_timestamp_nanos().div_euclid(1_000_000);

    i64::try_from(milliseconds).map_err(|_| {
        RepositoryError::new(
            RepositoryErrorKind::ConstraintViolation,
            "download timestamp is outside the supported range",
        )
    })
}

fn decode_timestamp(milliseconds: i64) -> Result<OffsetDateTime, RepositoryError> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(milliseconds) * 1_000_000)
        .map_err(|_| invalid_data("stored download timestamp is invalid"))
}

const fn encode_state(state: DownloadState) -> &'static str {
    match state {
        DownloadState::Queued => "queued",
        DownloadState::Inspecting => "inspecting",
        DownloadState::Downloading => "downloading",
        DownloadState::Paused => "paused",
        DownloadState::Finalizing => "finalizing",
        DownloadState::Completed => "completed",
        DownloadState::Failed => "failed",
        DownloadState::Cancelled => "cancelled",
        DownloadState::Interrupted => "interrupted",
    }
}

fn decode_state(value: &str) -> Result<DownloadState, RepositoryError> {
    match value {
        "queued" => Ok(DownloadState::Queued),
        "inspecting" => Ok(DownloadState::Inspecting),
        "downloading" => Ok(DownloadState::Downloading),
        "paused" => Ok(DownloadState::Paused),
        "finalizing" => Ok(DownloadState::Finalizing),
        "completed" => Ok(DownloadState::Completed),
        "failed" => Ok(DownloadState::Failed),
        "cancelled" => Ok(DownloadState::Cancelled),
        "interrupted" => Ok(DownloadState::Interrupted),
        _ => Err(invalid_data("stored lifecycle state is invalid")),
    }
}

const fn encode_resource_kind(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::Unknown => "unknown",
        ResourceKind::File => "file",
        ResourceKind::Hls => "hls",
        ResourceKind::Dash => "dash",
    }
}

fn decode_resource_kind(value: &str) -> Result<ResourceKind, RepositoryError> {
    match value {
        "unknown" => Ok(ResourceKind::Unknown),
        "file" => Ok(ResourceKind::File),
        "hls" => Ok(ResourceKind::Hls),
        "dash" => Ok(ResourceKind::Dash),
        _ => Err(invalid_data("stored resource kind is invalid")),
    }
}

const fn encode_failure_kind(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::Network => "network",
        FailureKind::Authentication => "authentication",
        FailureKind::RemoteRejected => "remote_rejected",
        FailureKind::InvalidResponse => "invalid_response",
        FailureKind::UnsupportedResource => "unsupported_resource",
        FailureKind::PermissionDenied => "permission_denied",
        FailureKind::DiskFull => "disk_full",
        FailureKind::Integrity => "integrity",
        FailureKind::Storage => "storage",
        FailureKind::Internal => "internal",
    }
}

fn decode_failure_kind(value: &str) -> Result<FailureKind, RepositoryError> {
    match value {
        "network" => Ok(FailureKind::Network),
        "authentication" => Ok(FailureKind::Authentication),
        "remote_rejected" => Ok(FailureKind::RemoteRejected),
        "invalid_response" => Ok(FailureKind::InvalidResponse),
        "unsupported_resource" => Ok(FailureKind::UnsupportedResource),
        "permission_denied" => Ok(FailureKind::PermissionDenied),
        "disk_full" => Ok(FailureKind::DiskFull),
        "integrity" => Ok(FailureKind::Integrity),
        "storage" => Ok(FailureKind::Storage),
        "internal" => Ok(FailureKind::Internal),
        _ => Err(invalid_data("stored failure kind is invalid")),
    }
}

fn encode_byte_count(value: u64) -> Result<i64, RepositoryError> {
    i64::try_from(value).map_err(|_| {
        RepositoryError::new(
            RepositoryErrorKind::ConstraintViolation,
            "download byte count exceeds the storage range",
        )
    })
}

fn decode_byte_count(value: i64) -> Result<u64, RepositoryError> {
    u64::try_from(value).map_err(|_| invalid_data("stored byte count is negative"))
}

fn invalid_data(message: &'static str) -> RepositoryError {
    RepositoryError::new(RepositoryErrorKind::InvalidData, message)
}

fn internal_error(message: &'static str) -> RepositoryError {
    RepositoryError::new(RepositoryErrorKind::Internal, message)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gunda_core::application::{DownloadRepository, RepositoryErrorKind};
    use gunda_core::download::{
        DownloadDestination, DownloadFailure, DownloadId, DownloadJob, DownloadOrigin,
        DownloadProgress, DownloadState, FailureKind, FileConflictPolicy, HeaderSensitivity,
        NewDownload, RequestContext, RequestHeader, ResolvedDestination, ResourceDescriptor,
        ResourceKind,
    };
    use tempfile::tempdir;
    use time::{Duration, OffsetDateTime};
    use url::Url;

    use super::SqliteDownloadRepository;

    fn sample_download(sensitivity: HeaderSensitivity) -> NewDownload {
        NewDownload::new(
            RequestContext::new(
                Url::parse("https://example.com/file.iso").expect("test URL must be valid"),
                vec![RequestHeader::new(
                    match sensitivity {
                        HeaderSensitivity::Public => "User-Agent",
                        HeaderSensitivity::Sensitive => "Authorization",
                    },
                    match sensitivity {
                        HeaderSensitivity::Public => "Gunda test",
                        HeaderSensitivity::Sensitive => "Bearer secret",
                    },
                    sensitivity,
                )],
            ),
            DownloadDestination::new(
                PathBuf::from("downloads").join("images"),
                Some("file.iso".to_owned()),
                FileConflictPolicy::Rename,
            ),
            DownloadOrigin::Desktop,
        )
    }

    fn browser_download() -> NewDownload {
        NewDownload::new(
            RequestContext::new(
                Url::parse("https://example.com/video.m3u8").expect("test URL must be valid"),
                Vec::new(),
            ),
            DownloadDestination::new(PathBuf::from("downloads"), None, FileConflictPolicy::Rename),
            DownloadOrigin::Browser {
                page_url: Url::parse("https://example.com/watch").expect("page URL must be valid"),
                page_title: Some("Example video".to_owned()),
            },
        )
    }

    fn test_id(value: i64) -> DownloadId {
        DownloadId::new(value).expect("test ID must be valid")
    }

    fn failed_job(mut job: DownloadJob) -> DownloadJob {
        let inspected_at = job.created_at() + Duration::seconds(1);
        let downloading_at = job.created_at() + Duration::seconds(2);
        let failed_at = job.created_at() + Duration::seconds(3);

        job.transition_to(DownloadState::Inspecting, inspected_at)
            .expect("inspection transition must succeed");

        job.set_resource(
            ResourceDescriptor::new(
                ResourceKind::File,
                Some("file.iso".to_owned()),
                Some("application/octet-stream".to_owned()),
            ),
            inspected_at,
        );

        job.resolve_destination(
            ResolvedDestination::new(PathBuf::from("downloads").join("images").join("file.iso")),
            inspected_at,
        );

        job.transition_to(DownloadState::Downloading, downloading_at)
            .expect("download transition must succeed");

        job.update_progress(
            DownloadProgress::new(512, Some(1024)).expect("progress must be valid"),
            downloading_at,
        );

        job.fail(
            DownloadFailure::new(
                FailureKind::Network,
                "connection closed before the response completed",
                true,
            ),
            failed_at,
        )
        .expect("failure transition must succeed");

        job
    }

    #[tokio::test]
    async fn created_job_is_persisted_before_it_is_returned() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        let created = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("download must be created");

        let loaded = repository
            .find_by_id(created.id())
            .await
            .expect("download query must succeed")
            .expect("download must exist");

        assert!(created == loaded);
        assert_eq!(loaded.state(), DownloadState::Queued);
        assert_eq!(loaded.id(), test_id(1));
    }

    #[tokio::test]
    async fn job_survives_repository_reopen() {
        let directory = tempdir().expect("temporary directory must exist");
        let database_path = directory.path().join("gunda.sqlite3");

        let repository = SqliteDownloadRepository::open(&database_path)
            .await
            .expect("repository must open");

        let created = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("download must be created");

        repository.close().await;

        let repository = SqliteDownloadRepository::open(&database_path)
            .await
            .expect("repository must reopen");

        let loaded = repository
            .find_by_id(created.id())
            .await
            .expect("download query must succeed")
            .expect("download must survive reopen");

        assert!(created == loaded);
    }

    #[tokio::test]
    async fn expected_stream_kind_survives_reopen_and_restart() {
        let directory = tempdir().expect("temporary directory must exist");
        let database_path = directory.path().join("gunda.sqlite3");
        let download = NewDownload::new(
            RequestContext::new(
                Url::parse("https://cdn.example.com/video?id=7").expect("test URL must be valid"),
                Vec::new(),
            )
            .with_expected_kind(ResourceKind::Hls),
            DownloadDestination::new(
                PathBuf::from("downloads"),
                Some("video.mp4".to_owned()),
                FileConflictPolicy::Rename,
            ),
            DownloadOrigin::Desktop,
        );

        let repository = SqliteDownloadRepository::open(&database_path)
            .await
            .expect("repository must open");
        let created = repository
            .create(download, OffsetDateTime::UNIX_EPOCH)
            .await
            .expect("download must be created");
        let mut job = failed_job(created);
        job.restart(job.updated_at() + Duration::seconds(1))
            .expect("failed job must restart");
        repository.save(&job).await.expect("job must be saved");
        repository.close().await;

        let repository = SqliteDownloadRepository::open(&database_path)
            .await
            .expect("repository must reopen");
        let loaded = repository
            .find_by_id(job.id())
            .await
            .expect("download query must succeed")
            .expect("download must exist");

        assert!(loaded.resource().is_none());
        assert_eq!(loaded.request().expected_kind(), Some(ResourceKind::Hls));
    }

    #[tokio::test]
    async fn missing_download_returns_none() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        let loaded = repository
            .find_by_id(test_id(404))
            .await
            .expect("download query must succeed");

        assert!(loaded.is_none());
    }

    #[tokio::test]
    async fn sensitive_headers_are_rejected_before_persistence() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        let result = repository
            .create(
                sample_download(HeaderSensitivity::Sensitive),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await;

        let error = match result {
            Ok(_) => panic!("sensitive headers must be rejected"),
            Err(error) => error,
        };

        assert_eq!(error.kind(), RepositoryErrorKind::SensitiveDataUnsupported);

        let loaded = repository
            .find_by_id(test_id(1))
            .await
            .expect("download query must succeed");

        assert!(loaded.is_none());
    }

    #[tokio::test]
    async fn browser_origin_is_persisted_with_the_page_it_came_from() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        let created = repository
            .create(browser_download(), OffsetDateTime::UNIX_EPOCH)
            .await
            .expect("a capture must be persisted");

        let stored = repository
            .find_by_id(created.id())
            .await
            .expect("download query must succeed")
            .expect("the capture must exist");

        let DownloadOrigin::Browser {
            page_url,
            page_title,
        } = stored.origin()
        else {
            panic!("a capture keeps its browser origin");
        };

        assert_eq!(page_url.as_str(), "https://example.com/watch");
        assert_eq!(page_title.as_deref(), Some("Example video"));
    }

    #[tokio::test]
    async fn list_restores_all_jobs_after_repository_reopen() {
        let directory = tempdir().expect("temporary directory must exist");
        let database_path = directory.path().join("gunda.sqlite3");

        let repository = SqliteDownloadRepository::open(&database_path)
            .await
            .expect("repository must open");

        let first = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("first download must be created");

        let second = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("second download must be created");

        repository.close().await;

        let repository = SqliteDownloadRepository::open(&database_path)
            .await
            .expect("repository must reopen");

        let loaded = repository.list().await.expect("downloads must be listed");

        let loaded_ids: Vec<DownloadId> = loaded.iter().map(DownloadJob::id).collect();

        assert_eq!(loaded_ids, vec![first.id(), second.id()]);
    }

    #[tokio::test]
    async fn listing_during_creation_observes_complete_jobs() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");
        let mut expected = Vec::new();

        for _ in 0..16 {
            let (listed, created) = tokio::join!(
                repository.list(),
                repository.create(
                    sample_download(HeaderSensitivity::Public),
                    OffsetDateTime::UNIX_EPOCH,
                ),
            );

            let listed = listed.expect("concurrent creation must not invalidate listing");
            let created = created.expect("creation must succeed");

            assert!(listed.len() == expected.len() || listed.len() == expected.len() + 1);

            expected.push(created);

            assert!(listed.as_slice() == &expected[..listed.len()]);
        }

        let loaded = repository.list().await.expect("final listing must succeed");

        assert!(loaded == expected);

        repository.close().await;
    }

    #[tokio::test]
    async fn timestamps_round_trip_at_database_precision() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        for nanos in [1_234_567_i128, -1, -1_234_567] {
            let input = OffsetDateTime::from_unix_timestamp_nanos(nanos)
                .expect("test timestamp must be valid");

            let created = repository
                .create(sample_download(HeaderSensitivity::Public), input)
                .await
                .expect("creation must succeed");

            let loaded = repository
                .find_by_id(created.id())
                .await
                .expect("lookup must succeed")
                .expect("job must exist");

            assert_eq!(
                created.created_at().unix_timestamp_nanos(),
                nanos.div_euclid(1_000_000) * 1_000_000,
            );

            assert!(created == loaded);
        }

        repository.close().await;
    }

    #[tokio::test]
    async fn invalid_stored_job_prevents_manager_startup() {
        use gunda_core::application::DownloadManager;

        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("first job must be created");

        let second = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("second job must be created");

        sqlx::query("UPDATE downloads SET source_url = 'invalid URL' WHERE id = $1")
            .bind(second.id().value())
            .execute(&repository.pool)
            .await
            .expect("test must introduce invalid stored data");

        let error = match DownloadManager::start(repository).await {
            Ok(_) => panic!("invalid data must prevent manager startup"),
            Err(error) => error,
        };

        assert_eq!(error.kind(), RepositoryErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn execution_metadata_migration_preserves_existing_jobs() {
        use sqlx::ConnectOptions;
        use sqlx::migrate::Migrator;
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

        let directory = tempdir().expect("temporary directory must exist");
        let database_path = directory.path().join("gunda.sqlite3");
        let old_migrations = tempdir().expect("temporary migration directory must exist");

        let initial_migration = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("migrations")
            .join("0001_create_downloads.sql");

        std::fs::copy(
            initial_migration,
            old_migrations.path().join("0001_create_downloads.sql"),
        )
        .expect("initial migration must be copied");

        let options = SqliteConnectOptions::new()
            .filename(&database_path)
            .create_if_missing(true)
            .foreign_keys(true)
            .disable_statement_logging();

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("old database must open");

        let migrator = Migrator::new(old_migrations.path())
            .await
            .expect("initial migrator must load");

        migrator
            .run(&pool)
            .await
            .expect("initial schema must be created");

        // The row is written with the original columns; later code expects later schemas.
        let download = sample_download(HeaderSensitivity::Public);
        let directory = super::path_codec::encode(download.destination().directory())
            .expect("the test directory must encode");
        let id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO downloads (
                source_url, origin, destination_directory, preferred_filename,
                conflict_policy, state, downloaded_bytes, created_at_unix_ms, updated_at_unix_ms
            )
            VALUES ($1, 'desktop', $2, 'file.iso', 'rename', 'queued', 0, 0, 0)
            RETURNING id
            "#,
        )
        .bind(download.request().url().as_str())
        .bind(directory)
        .fetch_one(&pool)
        .await
        .expect("job must be created using the original schema");
        sqlx::query(
            r#"
            INSERT INTO download_headers (download_id, position, name, value, sensitivity)
            VALUES ($1, 0, 'User-Agent', 'Gunda test', 'public')
            "#,
        )
        .bind(id)
        .execute(&pool)
        .await
        .expect("header must be created using the original schema");
        pool.close().await;
        let original = DownloadJob::new(test_id(id), download, OffsetDateTime::UNIX_EPOCH);

        let repository = SqliteDownloadRepository::open(&database_path)
            .await
            .expect("repository must open and apply pending migrations");

        let restored = repository
            .find_by_id(original.id())
            .await
            .expect("lookup must succeed")
            .expect("existing job must survive migration");

        assert!(restored == original);

        let metadata_is_absent: i64 = sqlx::query_scalar(
            r#"
            SELECT
                resolved_destination_path IS NULL
                AND resource_kind IS NULL
                AND resource_display_name IS NULL
                AND resource_content_type IS NULL
                AND last_failure_kind IS NULL
                AND last_failure_message IS NULL
                AND last_failure_retryable IS NULL
            FROM downloads
            WHERE id = $1
            "#,
        )
        .bind(original.id().value())
        .fetch_one(&repository.pool)
        .await
        .expect("new metadata columns must exist");

        assert_eq!(metadata_is_absent, 1);

        let queue_position: i64 =
            sqlx::query_scalar("SELECT queue_position FROM downloads WHERE id = $1")
                .bind(id)
                .fetch_one(&repository.pool)
                .await
                .expect("the queue position column must exist");
        assert_eq!(queue_position, id);

        repository.close().await;
    }

    #[tokio::test]
    async fn resource_metadata_requires_a_resource_kind() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        let job = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("job must be created");

        let error =
            sqlx::query("UPDATE downloads SET resource_display_name = 'file.iso' WHERE id = $1")
                .bind(job.id().value())
                .execute(&repository.pool)
                .await
                .expect_err("metadata without a resource kind must be rejected");

        assert!(
            error
                .as_database_error()
                .is_some_and(|error| error.is_check_violation())
        );

        sqlx::query(
            r#"
            UPDATE downloads
            SET resource_kind = 'file',
                resource_display_name = 'file.iso'
            WHERE id = $1
            "#,
        )
        .bind(job.id().value())
        .execute(&repository.pool)
        .await
        .expect("resource metadata with a kind must be accepted");

        repository.close().await;
    }

    #[tokio::test]
    async fn failure_metadata_requires_a_complete_description() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        let job = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("job must be created");

        let error = sqlx::query("UPDATE downloads SET last_failure_kind = 'network' WHERE id = $1")
            .bind(job.id().value())
            .execute(&repository.pool)
            .await
            .expect_err("partial failure metadata must be rejected");

        assert!(
            error
                .as_database_error()
                .is_some_and(|error| error.is_check_violation())
        );

        sqlx::query(
            r#"
            UPDATE downloads
            SET last_failure_kind = 'network',
                last_failure_message = 'connection closed',
                last_failure_retryable = 1
            WHERE id = $1
            "#,
        )
        .bind(job.id().value())
        .execute(&repository.pool)
        .await
        .expect("complete failure metadata must be accepted");

        let error = sqlx::query("UPDATE downloads SET last_failure_retryable = 2 WHERE id = $1")
            .bind(job.id().value())
            .execute(&repository.pool)
            .await
            .expect_err("invalid boolean representation must be rejected");

        assert!(
            error
                .as_database_error()
                .is_some_and(|error| error.is_check_violation())
        );

        repository.close().await;
    }

    #[tokio::test]
    async fn saved_job_survives_reopen_and_listing() {
        let directory = tempdir().expect("temporary directory must exist");
        let database_path = directory.path().join("gunda.sqlite3");

        let repository = SqliteDownloadRepository::open(&database_path)
            .await
            .expect("repository must open");

        let created = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("job must be created");

        let changed = failed_job(created);

        let saved = repository.save(&changed).await.expect("job must be saved");

        assert!(saved == changed);

        repository.close().await;

        let repository = SqliteDownloadRepository::open(&database_path)
            .await
            .expect("repository must reopen");

        let loaded = repository
            .find_by_id(saved.id())
            .await
            .expect("lookup must succeed")
            .expect("saved job must exist");

        assert!(loaded == saved);

        let listed = repository.list().await.expect("listing must succeed");

        assert!(listed == vec![saved]);

        repository.close().await;
    }

    #[tokio::test]
    async fn saving_a_missing_job_does_not_insert_it() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        let job = DownloadJob::new(
            test_id(404),
            sample_download(HeaderSensitivity::Public),
            OffsetDateTime::UNIX_EPOCH,
        );

        let error = match repository.save(&job).await {
            Ok(_) => panic!("saving a missing job must fail"),
            Err(error) => error,
        };

        assert_eq!(error.kind(), RepositoryErrorKind::NotFound);
        assert!(
            repository
                .list()
                .await
                .expect("listing must succeed")
                .is_empty()
        );

        repository.close().await;
    }

    #[tokio::test]
    async fn saving_rejects_changes_to_creation_metadata() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        let original = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("job must be created");

        let mut snapshot = original.snapshot();
        snapshot.created_at += Duration::seconds(1);

        let changed = DownloadJob::restore(snapshot);

        let error = match repository.save(&changed).await {
            Ok(_) => panic!("creation metadata must remain immutable"),
            Err(error) => error,
        };

        assert_eq!(error.kind(), RepositoryErrorKind::ConstraintViolation);

        let loaded = repository
            .find_by_id(original.id())
            .await
            .expect("lookup must succeed")
            .expect("original job must exist");

        assert!(loaded == original);

        repository.close().await;
    }

    #[tokio::test]
    async fn saving_normalizes_update_timestamp() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        let mut job = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("job must be created");

        for nanos in [1_234_567_i128, -1, -1_234_567] {
            let timestamp =
                OffsetDateTime::from_unix_timestamp_nanos(nanos).expect("timestamp must be valid");

            job.update_progress(DownloadProgress::default(), timestamp);

            let saved = repository.save(&job).await.expect("save must succeed");

            assert_eq!(
                saved.updated_at().unix_timestamp_nanos(),
                nanos.div_euclid(1_000_000) * 1_000_000,
            );

            let loaded = repository
                .find_by_id(job.id())
                .await
                .expect("lookup must succeed")
                .expect("job must exist");

            assert!(loaded == saved);
        }

        repository.close().await;
    }

    #[tokio::test]
    async fn byte_count_overflow_leaves_persisted_job_unchanged() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        let original = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("job must be created");

        let mut changed = original.clone();

        changed.update_progress(
            DownloadProgress::new(u64::MAX, None).expect("unknown total permits the domain value"),
            OffsetDateTime::UNIX_EPOCH + Duration::seconds(1),
        );

        let error = match repository.save(&changed).await {
            Ok(_) => panic!("unsupported byte count must be rejected"),
            Err(error) => error,
        };

        assert_eq!(error.kind(), RepositoryErrorKind::ConstraintViolation);

        let loaded = repository
            .find_by_id(original.id())
            .await
            .expect("lookup must succeed")
            .expect("original job must exist");

        assert!(loaded == original);

        repository.close().await;
    }

    #[tokio::test]
    async fn database_update_failure_preserves_previous_job() {
        let repository = SqliteDownloadRepository::open_in_memory()
            .await
            .expect("repository must open");

        let original = repository
            .create(
                sample_download(HeaderSensitivity::Public),
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .expect("job must be created");

        sqlx::query(
            r#"
            CREATE TRIGGER reject_download_updates
            BEFORE UPDATE ON downloads
            BEGIN
                SELECT RAISE(ABORT, 'test update rejection');
            END
            "#,
        )
        .execute(&repository.pool)
        .await
        .expect("failure injection trigger must be created");

        let changed = failed_job(original.clone());

        assert!(repository.save(&changed).await.is_err());

        let loaded = repository
            .find_by_id(original.id())
            .await
            .expect("lookup must succeed")
            .expect("original job must exist");

        assert!(loaded == original);

        repository.close().await;
    }
}
