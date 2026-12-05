use gunda_core::application::DownloadRepository;
use gunda_core::download::{
    DownloadDestination, DownloadId, DownloadOrigin, FileConflictPolicy, NewDownload,
    RequestContext,
};
use gunda_storage::{SealedCredentials, SqliteDownloadRepository};
use tempfile::tempdir;
use time::OffsetDateTime;
use url::Url;

async fn create_job(
    repository: &SqliteDownloadRepository,
    directory: &std::path::Path,
) -> DownloadId {
    repository
        .create(
            NewDownload::new(
                RequestContext::new(
                    Url::parse("https://example.com/master.m3u8").expect("valid URL"),
                    Vec::new(),
                ),
                DownloadDestination::new(directory.to_path_buf(), None, FileConflictPolicy::Rename),
                DownloadOrigin::Desktop,
            ),
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .expect("job must be created")
        .id()
}

fn sealed(byte: u8) -> SealedCredentials {
    SealedCredentials::new([byte; 12], vec![byte; 40]).expect("record is valid")
}

#[tokio::test]
async fn sealed_credentials_survive_reopen_and_are_replaced_in_place() {
    let directory = tempdir().expect("temporary directory must exist");
    let database = directory.path().join("gunda.sqlite3");
    let repository = SqliteDownloadRepository::open(&database)
        .await
        .expect("repository must open");
    let id = create_job(&repository, directory.path()).await;
    let store = repository.credential_store();

    store.save(id, &sealed(1)).await.expect("credentials save");
    store
        .save(id, &sealed(2))
        .await
        .expect("credentials are replaced");
    repository.close().await;

    let repository = SqliteDownloadRepository::open(&database)
        .await
        .expect("repository must reopen");
    let store = repository.credential_store();
    assert_eq!(
        store.find(id).await.expect("credentials load"),
        Some(sealed(2))
    );
    assert_eq!(store.ids().await.expect("ids load"), [id]);

    store.delete(id).await.expect("credentials delete");
    assert_eq!(store.find(id).await.expect("credentials load"), None);
    repository.close().await;
}

#[test]
fn an_empty_or_oversized_record_is_refused() {
    assert!(SealedCredentials::new([0; 12], Vec::new()).is_err());
    assert!(SealedCredentials::new([0; 12], vec![0; 64 * 1024 + 17]).is_err());
}
