//! Browser credentials for unfinished captured downloads.
//!
//! Values are sealed with a key from the OS keyring so a download can resume
//! after a restart. Without a keyring they stay in memory.

use std::collections::HashMap;
#[cfg(any(target_os = "linux", windows))]
use std::sync::Arc;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gunda_core::download::{DownloadId, HeaderSensitivity, RequestHeader};
use gunda_storage::{CREDENTIAL_NONCE_BYTES, SealedCredentials, SqliteCredentialStore};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::sync::OnceCell;
use tokio::time::timeout;

const KEYRING_SERVICE: &str = "io.github.aghastygd.gunda";
const KEYRING_ACCOUNT: &str = "download-credentials";

const KEY_BYTES: usize = 32;

// A locked keyring can block on an unlock prompt.
const KEYRING_DEADLINE: Duration = Duration::from_secs(15);

const RECORD_VERSION: u8 = 1;

pub(crate) type KeySource = fn() -> Option<[u8; KEY_BYTES]>;

pub(crate) struct CredentialVault {
    store: SqliteCredentialStore,
    key_source: KeySource,
    key: OnceCell<Option<LessSafeKey>>,
    memory: Mutex<HashMap<DownloadId, Vec<RequestHeader>>>,
    random: SystemRandom,
}

impl CredentialVault {
    pub(crate) fn new(store: SqliteCredentialStore, key_source: KeySource) -> Self {
        Self {
            store,
            key_source,
            key: OnceCell::new(),
            memory: Mutex::new(HashMap::new()),
            random: SystemRandom::new(),
        }
    }

    pub(crate) async fn keep(&self, id: DownloadId, headers: Vec<RequestHeader>) {
        if headers.is_empty() {
            return;
        }
        self.memory().insert(id, headers.clone());

        let sealed = match self.key().await {
            Some(key) => seal(key, &self.random, record_aad(id), &headers),
            None => None,
        };
        match sealed {
            Some(sealed) => {
                let _ = self.store.save(id, &sealed).await;
            }
            // Don't leave an older capture's record behind.
            None => {
                let _ = self.store.delete(id).await;
            }
        }
    }

    pub(crate) async fn headers(&self, id: DownloadId) -> Vec<RequestHeader> {
        if let Some(headers) = self.memory().get(&id) {
            return headers.clone();
        }

        let Ok(Some(sealed)) = self.store.find(id).await else {
            return Vec::new();
        };
        let opened = match self.key().await {
            Some(key) => open(key, record_aad(id), &sealed),
            None => None,
        };
        let Some(headers) = opened else {
            // The key changed or the keyring is gone.
            let _ = self.store.delete(id).await;
            return Vec::new();
        };

        self.memory().insert(id, headers.clone());
        headers
    }

    pub(crate) async fn forget(&self, id: DownloadId) {
        self.memory().remove(&id);
        let _ = self.store.delete(id).await;
    }

    pub(crate) async fn retain(&self, needed: impl Fn(DownloadId) -> bool) {
        let Ok(ids) = self.store.ids().await else {
            return;
        };
        for id in ids.into_iter().filter(|id| !needed(*id)) {
            self.forget(id).await;
        }
    }

    pub(crate) async fn seal_capture(
        &self,
        id: u64,
        headers: &[RequestHeader],
    ) -> Option<SealedCredentials> {
        if headers.is_empty() {
            return None;
        }
        seal(self.key().await?, &self.random, capture_aad(id), headers)
    }

    pub(crate) async fn open_capture(
        &self,
        id: u64,
        sealed: &SealedCredentials,
    ) -> Vec<RequestHeader> {
        match self.key().await {
            Some(key) => open(key, capture_aad(id), sealed).unwrap_or_default(),
            None => Vec::new(),
        }
    }

    async fn key(&self) -> Option<&LessSafeKey> {
        self.key
            .get_or_init(|| async {
                let source = self.key_source;
                let bytes = timeout(KEYRING_DEADLINE, tokio::task::spawn_blocking(source))
                    .await
                    .ok()?
                    .ok()??;
                UnboundKey::new(&CHACHA20_POLY1305, &bytes)
                    .ok()
                    .map(LessSafeKey::new)
            })
            .await
            .as_ref()
    }

    fn memory(&self) -> MutexGuard<'_, HashMap<DownloadId, Vec<RequestHeader>>> {
        self.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) fn keyring_key() -> Option<[u8; KEY_BYTES]> {
    let store = platform_store()?;
    let entry = keyring_core::Entry::new_in_store(&store, KEYRING_SERVICE, KEYRING_ACCOUNT).ok()?;

    match entry.get_secret() {
        Ok(secret) => <[u8; KEY_BYTES]>::try_from(secret.as_slice()).ok(),
        Err(keyring_core::Error::NoEntry) => {
            let mut key = [0; KEY_BYTES];
            SystemRandom::new().fill(&mut key).ok()?;
            entry.set_secret(&key).ok()?;
            Some(key)
        }
        Err(_) => None,
    }
}

pub(crate) const fn no_keyring() -> Option<[u8; KEY_BYTES]> {
    None
}

#[cfg(target_os = "linux")]
fn platform_store() -> Option<Arc<keyring_core::CredentialStore>> {
    let store: Arc<keyring_core::CredentialStore> =
        zbus_secret_service_keyring_store::Store::new().ok()?;
    Some(store)
}

#[cfg(windows)]
fn platform_store() -> Option<Arc<keyring_core::CredentialStore>> {
    let store: Arc<keyring_core::CredentialStore> =
        windows_native_keyring_store::Store::new().ok()?;
    Some(store)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn platform_store() -> Option<std::sync::Arc<keyring_core::CredentialStore>> {
    None
}

// The id as AAD keeps a record from being opened under another download.
fn record_aad(id: DownloadId) -> Aad<[u8; 8]> {
    Aad::from(id.value().to_be_bytes())
}

// The prefix keeps a capture record from opening as a download's, and back.
fn capture_aad(id: u64) -> Aad<[u8; 16]> {
    let mut aad = [0; 16];
    aad[..8].copy_from_slice(b"capture\0");
    aad[8..].copy_from_slice(&id.to_be_bytes());
    Aad::from(aad)
}

fn seal<A: AsRef<[u8]>>(
    key: &LessSafeKey,
    random: &SystemRandom,
    aad: Aad<A>,
    headers: &[RequestHeader],
) -> Option<SealedCredentials> {
    let mut record = encode(headers)?;
    let mut nonce = [0; CREDENTIAL_NONCE_BYTES];
    random.fill(&mut nonce).ok()?;
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), aad, &mut record)
        .ok()?;
    SealedCredentials::new(nonce, record).ok()
}

fn open<A: AsRef<[u8]>>(
    key: &LessSafeKey,
    aad: Aad<A>,
    sealed: &SealedCredentials,
) -> Option<Vec<RequestHeader>> {
    let mut record = sealed.sealed().to_vec();
    let headers = key
        .open_in_place(
            Nonce::assume_unique_for_key(*sealed.nonce()),
            aad,
            &mut record,
        )
        .ok()
        .and_then(|plain| decode(plain));
    record.fill(0);
    headers
}

// Version byte, then u16 name length, name, u32 value length, value.
fn encode(headers: &[RequestHeader]) -> Option<Vec<u8>> {
    let mut record = vec![RECORD_VERSION];
    for header in headers {
        let name = header.name().as_bytes();
        let value = header.value().as_bytes();
        record.extend_from_slice(&u16::try_from(name.len()).ok()?.to_be_bytes());
        record.extend_from_slice(name);
        record.extend_from_slice(&u32::try_from(value.len()).ok()?.to_be_bytes());
        record.extend_from_slice(value);
    }
    Some(record)
}

fn decode(record: &[u8]) -> Option<Vec<RequestHeader>> {
    let (&version, mut rest) = record.split_first()?;
    if version != RECORD_VERSION {
        return None;
    }

    let mut headers = Vec::new();
    while !rest.is_empty() {
        let (length, tail) = rest.split_first_chunk::<2>()?;
        let (name, tail) = tail.split_at_checked(usize::from(u16::from_be_bytes(*length)))?;
        let (length, tail) = tail.split_first_chunk::<4>()?;
        let (value, tail) =
            tail.split_at_checked(usize::try_from(u32::from_be_bytes(*length)).ok()?)?;
        headers.push(RequestHeader::new(
            str::from_utf8(name).ok()?,
            str::from_utf8(value).ok()?,
            HeaderSensitivity::Sensitive,
        ));
        rest = tail;
    }
    Some(headers)
}

#[cfg(test)]
mod tests {
    use gunda_core::application::DownloadRepository;
    use gunda_core::download::{
        DownloadDestination, DownloadId, DownloadOrigin, FileConflictPolicy, HeaderSensitivity,
        NewDownload, RequestContext, RequestHeader,
    };
    use gunda_storage::{SealedCredentials, SqliteDownloadRepository};
    use tempfile::TempDir;
    use time::OffsetDateTime;
    use url::Url;

    use super::CredentialVault;

    fn fixed_key() -> Option<[u8; 32]> {
        Some([7; 32])
    }

    fn other_key() -> Option<[u8; 32]> {
        Some([9; 32])
    }

    fn no_keyring() -> Option<[u8; 32]> {
        None
    }

    fn cookie(value: &str) -> Vec<RequestHeader> {
        vec![RequestHeader::new(
            "cookie",
            value,
            HeaderSensitivity::Sensitive,
        )]
    }

    async fn repository() -> (TempDir, SqliteDownloadRepository, DownloadId, DownloadId) {
        let directory = tempfile::tempdir().expect("temporary directory");
        let repository = SqliteDownloadRepository::open(directory.path().join("gunda.sqlite3"))
            .await
            .expect("repository opens");
        let mut ids = Vec::new();
        for _ in 0..2 {
            let job = repository
                .create(
                    NewDownload::new(
                        RequestContext::new(
                            Url::parse("https://example.com/video.mp4").expect("valid URL"),
                            Vec::new(),
                        ),
                        DownloadDestination::new(
                            directory.path().to_path_buf(),
                            None,
                            FileConflictPolicy::Rename,
                        ),
                        DownloadOrigin::Desktop,
                    ),
                    OffsetDateTime::UNIX_EPOCH,
                )
                .await
                .expect("job is created");
            ids.push(job.id());
        }
        (directory, repository, ids[0], ids[1])
    }

    #[tokio::test]
    async fn credentials_survive_a_restart_without_being_stored_in_the_clear() {
        let (_directory, repository, id, _) = repository().await;
        let vault = CredentialVault::new(repository.credential_store(), fixed_key);
        vault.keep(id, cookie("session=secret")).await;

        let stored = repository
            .credential_store()
            .find(id)
            .await
            .expect("record loads")
            .expect("record is stored");
        assert!(
            !stored
                .sealed()
                .windows(b"secret".len())
                .any(|window| window == b"secret")
        );

        let restarted = CredentialVault::new(repository.credential_store(), fixed_key);
        assert_eq!(restarted.headers(id).await, cookie("session=secret"));
    }

    #[tokio::test]
    async fn a_record_moved_to_another_download_does_not_open() {
        let (_directory, repository, first, second) = repository().await;
        let store = repository.credential_store();
        CredentialVault::new(store.clone(), fixed_key)
            .keep(first, cookie("session=secret"))
            .await;
        let record = store.find(first).await.expect("loads").expect("stored");
        store
            .save(
                second,
                &SealedCredentials::new(*record.nonce(), record.sealed().to_vec())
                    .expect("valid record"),
            )
            .await
            .expect("saves");

        let restarted = CredentialVault::new(store.clone(), fixed_key);
        assert!(restarted.headers(second).await.is_empty());
        assert_eq!(store.find(second).await.expect("loads"), None);
    }

    #[tokio::test]
    async fn a_replaced_key_drops_records_it_cannot_open() {
        let (_directory, repository, id, _) = repository().await;
        let store = repository.credential_store();
        CredentialVault::new(store.clone(), fixed_key)
            .keep(id, cookie("session=secret"))
            .await;

        let restarted = CredentialVault::new(store.clone(), other_key);
        assert!(restarted.headers(id).await.is_empty());
        assert_eq!(store.find(id).await.expect("loads"), None);
    }

    #[tokio::test]
    async fn without_a_keyring_credentials_stay_in_memory() {
        let (_directory, repository, id, _) = repository().await;
        let store = repository.credential_store();
        let vault = CredentialVault::new(store.clone(), no_keyring);
        vault.keep(id, cookie("session=secret")).await;

        assert_eq!(vault.headers(id).await, cookie("session=secret"));
        assert!(store.ids().await.expect("ids load").is_empty());

        vault.forget(id).await;
        assert!(vault.headers(id).await.is_empty());
    }

    #[tokio::test]
    async fn finished_downloads_lose_their_stored_credentials() {
        let (_directory, repository, kept, finished) = repository().await;
        let store = repository.credential_store();
        let vault = CredentialVault::new(store.clone(), fixed_key);
        vault.keep(kept, cookie("a=1")).await;
        vault.keep(finished, cookie("b=2")).await;

        vault.retain(|id| id == kept).await;

        assert_eq!(store.ids().await.expect("ids load"), [kept]);
    }

    #[tokio::test]
    async fn capture_credentials_open_only_for_the_same_capture() {
        let (_directory, repository, download, _) = repository().await;
        let vault = CredentialVault::new(repository.credential_store(), fixed_key);
        let sealed = vault
            .seal_capture(download.value().unsigned_abs(), &cookie("session=secret"))
            .await
            .expect("capture credentials are sealed");
        assert!(
            !sealed
                .sealed()
                .windows(b"secret".len())
                .any(|window| window == b"secret")
        );

        let restarted = CredentialVault::new(repository.credential_store(), fixed_key);
        let id = download.value().unsigned_abs();
        assert_eq!(
            restarted.open_capture(id, &sealed).await,
            cookie("session=secret")
        );
        assert!(restarted.open_capture(id + 1, &sealed).await.is_empty());

        repository
            .credential_store()
            .save(download, &sealed)
            .await
            .expect("saves");
        assert!(restarted.headers(download).await.is_empty());
    }
}
