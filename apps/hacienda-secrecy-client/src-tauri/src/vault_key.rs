//! Vault key provisioning and management.
//!
//! The vault key is distinct from the pseudonymization key and is used exclusively
//! for encrypting/decrypting original document blobs in the SQLite vault.
//! It is provisioned from the OS keyring under a separate entry and follows
//! the same initialization lock discipline as the pseudonymization key.

use keyring::Entry;
use std::{
    fmt,
    fs::File,
    path::Path,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

/// Keyring service name for the vault key.
const VAULT_KEYRING_SERVICE: &str = "org.hacienda.secrecy-client";
/// Keyring user/entry name for the vault key.
const VAULT_KEYRING_USER: &str = "local-full-vault-key-v1";
/// Initialization lock file for the vault key.
const VAULT_KEY_INIT_LOCK_FILE: &str = "local-vault-key-initialization.lock";
/// Upper bound on waiting for another launch to release the initialization lock.
const VAULT_KEY_INIT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const VAULT_KEY_INIT_LOCK_POLL: Duration = Duration::from_millis(20);

/// Size of the vault key in bytes (32 bytes for XChaCha20Poly1305).
pub const VAULT_KEY_BYTES: usize = 32;

/// Errors that can occur during vault key operations.
#[derive(Debug, PartialEq, Eq)]
pub enum VaultKeyError {
    /// The OS keyring is locked or inaccessible.
    Locked,
    /// The key bytes are invalid (wrong length).
    InvalidKey,
    /// The system random source is unavailable.
    RandomSourceUnavailable,
    /// Existing vault data found but no key available — never regenerate.
    ExistingDataWithoutKey,
    /// Storage is unavailable (filesystem error, lock contention timeout).
    StorageUnavailable,
}

impl fmt::Display for VaultKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VaultKeyError::Locked => f.write_str("vault keyring is locked"),
            VaultKeyError::InvalidKey => f.write_str("vault key has invalid length"),
            VaultKeyError::RandomSourceUnavailable => {
                f.write_str("random source unavailable for vault key")
            }
            VaultKeyError::ExistingDataWithoutKey => {
                f.write_str("vault data exists but key is missing")
            }
            VaultKeyError::StorageUnavailable => f.write_str("vault key storage unavailable"),
        }
    }
}

impl std::error::Error for VaultKeyError {}

/// Trait for vault key storage backends.
trait VaultKeyStore: Send + Sync {
    fn load_or_create(
        &self,
        root: &Path,
    ) -> Result<Zeroizing<[u8; VAULT_KEY_BYTES]>, VaultKeyError>;
}

/// OS credential store for the vault key.
struct OsVaultKeyStore;

impl VaultKeyStore for OsVaultKeyStore {
    fn load_or_create(
        &self,
        root: &Path,
    ) -> Result<Zeroizing<[u8; VAULT_KEY_BYTES]>, VaultKeyError> {
        let entry = Entry::new(VAULT_KEYRING_SERVICE, VAULT_KEYRING_USER)
            .map_err(|_| VaultKeyError::Locked)?;
        load_or_create_vault_key(
            root,
            || match entry.get_secret() {
                Ok(secret) => Ok(Some(secret)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(_) => Err(VaultKeyError::Locked),
            },
            |secret| entry.set_secret(secret).map_err(|_| VaultKeyError::Locked),
        )
    }
}

/// Exclusive initialization lock for the vault key.
///
/// Serialises the read/decide/write sequence across processes sharing the same
/// app data root using an OS advisory lock. The lock is held by the kernel
/// and released when the process exits or crashes.
struct VaultKeyInitializationLock {
    file: File,
}

impl VaultKeyInitializationLock {
    fn acquire(root: &Path) -> Result<Self, VaultKeyError> {
        Self::acquire_with(root, VAULT_KEY_INIT_LOCK_TIMEOUT, VAULT_KEY_INIT_LOCK_POLL)
    }

    fn acquire_with(root: &Path, timeout: Duration, poll: Duration) -> Result<Self, VaultKeyError> {
        std::fs::create_dir_all(root).map_err(|_| VaultKeyError::StorageUnavailable)?;
        let path = root.join(VAULT_KEY_INIT_LOCK_FILE);

        // Reject an existing link before opening it.
        if std::fs::symlink_metadata(&path)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(VaultKeyError::StorageUnavailable);
        }

        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options
            .open(&path)
            .map_err(|_| VaultKeyError::StorageUnavailable)?;
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(VaultKeyError::StorageUnavailable)?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(_)) => {
                    return Err(VaultKeyError::StorageUnavailable)
                }
            }
            if Instant::now() >= deadline {
                return Err(VaultKeyError::StorageUnavailable);
            }
            std::thread::sleep(poll);
        }
    }
}

impl Drop for VaultKeyInitializationLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Load or create the vault key from the OS keyring.
///
/// The keyring write is an upsert, so the whole initialization is serialized:
/// only one launch may generate and commit the key.
fn load_or_create_vault_key(
    root: &Path,
    get: impl Fn() -> Result<Option<Vec<u8>>, VaultKeyError>,
    set: impl Fn(&[u8]) -> Result<(), VaultKeyError>,
) -> Result<Zeroizing<[u8; VAULT_KEY_BYTES]>, VaultKeyError> {
    if let Some(secret) = get()? {
        return vault_key_from_bytes(secret);
    }
    // Serialize the whole initialization under the lock.
    let _initialization_lock = VaultKeyInitializationLock::acquire(root)?;
    // Re-read under the lock: another launch may have committed the key while this
    // one was waiting for it.
    if let Some(secret) = get()? {
        return vault_key_from_bytes(secret);
    }
    // Refuse to create a key if vault artifacts already exist.
    if crate::has_existing_local_data(root).map_err(|_| VaultKeyError::StorageUnavailable)? {
        return Err(VaultKeyError::ExistingDataWithoutKey);
    }
    let mut secret = Zeroizing::new([0_u8; VAULT_KEY_BYTES]);
    getrandom::fill(&mut *secret).map_err(|_| VaultKeyError::RandomSourceUnavailable)?;
    set(secret.as_ref())?;
    // Re-read so the returned key is the item committed to the OS store.
    vault_key_from_bytes(get()?.ok_or(VaultKeyError::Locked)?)
}

/// Convert raw bytes to a vault key.
fn vault_key_from_bytes(
    secret: Vec<u8>,
) -> Result<Zeroizing<[u8; VAULT_KEY_BYTES]>, VaultKeyError> {
    let secret = Zeroizing::new(secret);
    let key: [u8; VAULT_KEY_BYTES] = secret
        .as_slice()
        .try_into()
        .map_err(|_| VaultKeyError::InvalidKey)?;
    Ok(Zeroizing::new(key))
}

/// Resolver for the vault key used by the SQLite vault.
pub struct VaultKeyResolver(pub Zeroizing<[u8; VAULT_KEY_BYTES]>);

impl VaultKeyResolver {
    /// Load or create the vault key from the OS keyring.
    pub fn load_or_create(root: &Path) -> Result<Self, VaultKeyError> {
        OsVaultKeyStore.load_or_create(root).map(Self)
    }

    /// Get the key bytes for encryption/decryption operations.
    pub fn key(&self) -> &Zeroizing<[u8; VAULT_KEY_BYTES]> {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        fs,
        path::PathBuf,
    };

    fn test_root() -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("hacienda-vault-key-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).expect("create test root");
        root
    }

    #[test]
    fn fresh_install_creates_vault_key() {
        let root = test_root();
        let stored = RefCell::new(None);
        let sets = Cell::new(0);
        let key = load_or_create_vault_key(
            &root,
            || Ok(stored.borrow().clone()),
            |secret| {
                sets.set(sets.get() + 1);
                *stored.borrow_mut() = Some(secret.to_vec());
                Ok(())
            },
        )
        .expect("fresh installation initializes vault key");
        assert_eq!(sets.get(), 1);
        assert_eq!(stored.borrow().as_deref(), Some(key.as_ref()));
        assert_eq!(key.len(), VAULT_KEY_BYTES);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_key_with_existing_vault_data_refuses_creation() {
        let root = test_root();
        fs::write(root.join("vault.sqlite"), b"synthetic vault artifact").unwrap();
        let sets = Cell::new(0);
        assert_eq!(
            load_or_create_vault_key(
                &root,
                || Ok(None),
                |_| {
                    sets.set(sets.get() + 1);
                    Ok(())
                }
            )
            .map(|_| ()),
            Err(VaultKeyError::ExistingDataWithoutKey)
        );
        assert_eq!(sets.get(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sqlite_sidecars_also_block_key_regeneration() {
        for artifact in [
            "vault.sqlite-wal",
            "vault.sqlite-shm",
            "vault.sqlite-journal",
        ] {
            let root = test_root();
            fs::write(root.join(artifact), b"synthetic sqlite artifact").unwrap();
            let sets = Cell::new(0);
            assert_eq!(
                load_or_create_vault_key(
                    &root,
                    || Ok(None),
                    |_| {
                        sets.set(sets.get() + 1);
                        Ok(())
                    }
                )
                .map(|_| ()),
                Err(VaultKeyError::ExistingDataWithoutKey),
                "{artifact} must prevent generating a replacement key"
            );
            assert_eq!(sets.get(), 0, "{artifact} must not be overwritten");
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn empty_vault_directory_allows_first_run() {
        let root = test_root();
        fs::create_dir(root.join("vault")).unwrap();
        let sets = Cell::new(0);
        let stored = RefCell::new(None);
        let key = load_or_create_vault_key(
            &root,
            || Ok(stored.borrow().clone()),
            |secret| {
                sets.set(sets.get() + 1);
                *stored.borrow_mut() = Some(secret.to_vec());
                Ok(())
            },
        )
        .expect("empty vault does not block first-run initialization");
        assert_eq!(sets.get(), 1);
        assert_eq!(stored.borrow().as_deref(), Some(key.as_ref()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn symlinked_vault_path_fails_closed() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let root = test_root();
            let elsewhere =
                std::env::temp_dir().join(format!("hacienda-vault-link-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&elsewhere).unwrap();
            symlink(&elsewhere, root.join("vault")).unwrap();
            assert_eq!(
                load_or_create_vault_key(&root, || Ok(None), |_| panic!("no write")).map(|_| ()),
                Err(VaultKeyError::ExistingDataWithoutKey)
            );
            fs::remove_dir_all(elsewhere).unwrap();
            fs::remove_dir_all(root).unwrap();
        }
    }
}
