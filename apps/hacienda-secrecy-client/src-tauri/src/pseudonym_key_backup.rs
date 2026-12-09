//! Encrypted, user-initiated backup format for LocalFull pseudonym keys.

use argon2::Argon2;
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    XChaCha20Poly1305, XNonce,
};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

const MAGIC: &[u8; 8] = b"HCKEY\x00\x01\n";
const SALT_BYTES: usize = 16;
const NONCE_BYTES: usize = 24;
const KEY_BYTES: usize = 64;
const CHECKSUM_BYTES: usize = 32;
const MAX_PASSPHRASE_CHARS: usize = 1024;
pub const MAX_BACKUP_BYTES: usize = 1_048_576;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupError {
    Missing,
    Corrupt,
    WrongPassphrase,
    InvalidKeySet,
    InvalidPassphrase,
    TooLarge,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    version: u8,
    vault_id: String,
    active: String,
    keys: Vec<BackupKey>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BackupKey {
    id: String,
    material: Vec<u8>,
}

impl Drop for Payload {
    fn drop(&mut self) {
        for key in &mut self.keys {
            key.material.zeroize();
        }
    }
}

impl Drop for BackupKey {
    fn drop(&mut self) {
        self.material.zeroize();
    }
}

pub struct RestoredKeySet {
    pub vault_id: String,
    pub active: String,
    pub keys: Vec<(String, Zeroizing<[u8; KEY_BYTES]>)>,
}

pub fn encrypt(
    vault_id: &str,
    active: &str,
    keys: &[(String, Zeroizing<[u8; KEY_BYTES]>)],
    passphrase: &str,
) -> Result<Vec<u8>, BackupError> {
    if !valid_passphrase(passphrase) {
        return Err(BackupError::InvalidPassphrase);
    }
    if vault_id.is_empty() || !valid_key_set(active, keys) {
        return Err(BackupError::InvalidKeySet);
    }
    let payload = Payload {
        version: 1,
        vault_id: vault_id.to_owned(),
        active: active.to_owned(),
        keys: keys
            .iter()
            .map(|(id, material)| BackupKey {
                id: id.clone(),
                material: material.to_vec(),
            })
            .collect(),
    };
    let plaintext = Zeroizing::new(serde_json::to_vec(&payload).map_err(|_| BackupError::Corrupt)?);

    let mut salt = [0u8; SALT_BYTES];
    let mut nonce = [0u8; NONCE_BYTES];
    getrandom::fill(&mut salt).map_err(|_| BackupError::Corrupt)?;
    getrandom::fill(&mut nonce).map_err(|_| BackupError::Corrupt)?;
    let key = derive_key(passphrase, &salt)?;
    let cipher =
        XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| BackupError::Corrupt)?;
    let nonce = XNonce::from(nonce);
    let ciphertext = cipher
        .encrypt(&nonce, plaintext.as_ref())
        .map_err(|_| BackupError::Corrupt)?;

    let mut output = Vec::with_capacity(MAGIC.len() + SALT_BYTES + NONCE_BYTES + ciphertext.len());
    output.extend_from_slice(MAGIC);
    output.extend_from_slice(&salt);
    output.extend_from_slice(&nonce);
    output.extend_from_slice(&ciphertext);
    let checksum = *blake3::hash(&output).as_bytes();
    output.extend_from_slice(&checksum);
    if output.len() > MAX_BACKUP_BYTES {
        return Err(BackupError::TooLarge);
    }
    Ok(output)
}

pub fn decrypt(input: &[u8], passphrase: &str) -> Result<RestoredKeySet, BackupError> {
    if !valid_passphrase(passphrase) {
        return Err(BackupError::InvalidPassphrase);
    }
    let header_len = MAGIC.len() + SALT_BYTES + NONCE_BYTES;
    if input.is_empty() {
        return Err(BackupError::Missing);
    }
    if input.len() > MAX_BACKUP_BYTES {
        return Err(BackupError::TooLarge);
    }
    if input.len() < header_len + 16 + CHECKSUM_BYTES || !input.starts_with(MAGIC) {
        return Err(BackupError::Corrupt);
    }
    let checksum_start = input.len() - CHECKSUM_BYTES;
    if blake3::hash(&input[..checksum_start]).as_bytes() != &input[checksum_start..] {
        return Err(BackupError::Corrupt);
    }
    let salt_start = MAGIC.len();
    let nonce_start = salt_start + SALT_BYTES;
    let ciphertext_start = nonce_start + NONCE_BYTES;
    let nonce: [u8; NONCE_BYTES] = input[nonce_start..ciphertext_start]
        .try_into()
        .map_err(|_| BackupError::Corrupt)?;
    let nonce = XNonce::from(nonce);
    let key = derive_key(passphrase, &input[salt_start..nonce_start])?;
    let cipher =
        XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| BackupError::Corrupt)?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(&nonce, &input[ciphertext_start..checksum_start])
            .map_err(|_| BackupError::WrongPassphrase)?,
    );
    let payload: Payload = serde_json::from_slice(&plaintext).map_err(|_| BackupError::Corrupt)?;
    if payload.version != 1 {
        return Err(BackupError::Corrupt);
    }
    if payload.vault_id.is_empty() {
        return Err(BackupError::Corrupt);
    }
    let mut seen = std::collections::HashSet::new();
    let mut keys = Vec::with_capacity(payload.keys.len());
    for entry in &payload.keys {
        if !valid_id(&entry.id)
            || !seen.insert(entry.id.clone())
            || entry.material.len() != KEY_BYTES
        {
            return Err(BackupError::Corrupt);
        }
        let mut material = Zeroizing::new([0u8; KEY_BYTES]);
        material.copy_from_slice(&entry.material);
        keys.push((entry.id.clone(), material));
    }
    if !valid_id(&payload.active) || !seen.contains(&payload.active) || keys.is_empty() {
        return Err(BackupError::Corrupt);
    }
    Ok(RestoredKeySet {
        vault_id: payload.vault_id.clone(),
        active: payload.active.clone(),
        keys,
    })
}

fn derive_key(passphrase: &str, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, BackupError> {
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, key.as_mut())
        .map_err(|_| BackupError::Corrupt)?;
    Ok(key)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 16
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn valid_passphrase(passphrase: &str) -> bool {
    let length = passphrase.chars().count();
    (12..=MAX_PASSPHRASE_CHARS).contains(&length)
}

fn valid_key_set(active: &str, keys: &[(String, Zeroizing<[u8; KEY_BYTES]>)]) -> bool {
    let ids: std::collections::HashSet<_> = keys.iter().map(|(id, _)| id.as_str()).collect();
    valid_id(active)
        && ids.len() == keys.len()
        && ids.contains(active)
        && ids.iter().all(|id| valid_id(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<(String, Zeroizing<[u8; KEY_BYTES]>)> {
        vec![
            ("local".into(), Zeroizing::new([7; KEY_BYTES])),
            ("k0123456789abcde".into(), Zeroizing::new([9; KEY_BYTES])),
        ]
    }

    #[test]
    fn round_trip_preserves_active_and_retired_key_ids_and_bytes() {
        let keys = fixture();
        let encrypted = encrypt(
            "vault-synthetic",
            "k0123456789abcde",
            &keys,
            "synthetic passphrase",
        )
        .unwrap();
        let restored = decrypt(&encrypted, "synthetic passphrase").unwrap();
        assert_eq!(restored.vault_id, "vault-synthetic");
        assert_eq!(restored.active, "k0123456789abcde");
        assert_eq!(restored.keys.len(), 2);
        assert_eq!(restored.keys[0].0, "local");
        assert_eq!(*restored.keys[0].1, [7; KEY_BYTES]);
        assert_eq!(restored.keys[1].0, "k0123456789abcde");
        assert_eq!(*restored.keys[1].1, [9; KEY_BYTES]);
    }

    #[test]
    fn rejects_short_wrong_and_corrupt_backup_inputs() {
        let encrypted = encrypt(
            "vault-synthetic",
            "local",
            &fixture(),
            "correct synthetic passphrase",
        )
        .unwrap();
        assert!(matches!(
            encrypt("vault-synthetic", "local", &fixture(), "short"),
            Err(BackupError::InvalidPassphrase)
        ));
        assert!(matches!(
            decrypt(&encrypted, "wrong passphrase"),
            Err(BackupError::WrongPassphrase)
        ));
        let mut corrupt = encrypted;
        corrupt[20] ^= 1;
        assert!(matches!(
            decrypt(&corrupt, "correct synthetic passphrase"),
            Err(BackupError::Corrupt)
        ));
        assert!(matches!(
            decrypt(&[], "correct synthetic passphrase"),
            Err(BackupError::Missing)
        ));
        assert!(matches!(
            decrypt(
                &vec![0; MAX_BACKUP_BYTES + 1],
                "correct synthetic passphrase"
            ),
            Err(BackupError::TooLarge)
        ));
    }

    #[test]
    fn rotation_backup_creation_refuses_unrestorable_size() {
        let keys: Vec<_> = (0..6_000)
            .map(|index| {
                (
                    format!("k{index:015x}"),
                    Zeroizing::new([index as u8; KEY_BYTES]),
                )
            })
            .collect();
        assert!(matches!(
            encrypt(
                "vault-synthetic",
                "k000000000000000",
                &keys,
                "synthetic passphrase"
            ),
            Err(BackupError::TooLarge)
        ));
    }

    #[test]
    fn rejects_invalid_retired_key_id_before_encryption() {
        let keys = vec![
            ("local".to_owned(), Zeroizing::new([1_u8; KEY_BYTES])),
            ("retired-key".to_owned(), Zeroizing::new([2_u8; KEY_BYTES])),
        ];
        assert!(matches!(
            encrypt("vault-synthetic", "local", &keys, "synthetic passphrase"),
            Err(BackupError::InvalidKeySet)
        ));
    }
}
