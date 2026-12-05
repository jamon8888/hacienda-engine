# Local pseudonym key rotation and recovery

The Secrecy Client's **Clé de pseudonymisation** controls rotate and restore for the LocalFull pseudonymization keys held in the OS credential store. It does not back up or restore the distinct SQLite vault encryption key or encrypted original documents.

## Rotation

1. Enter a unique backup passphrase of 12 to 1,024 characters. Hacienda derives an encryption key with Argon2id and encrypts the key set with XChaCha20-Poly1305.
2. Choose a new `.hckey` file location. Hacienda creates the encrypted backup with restrictive owner-only permissions on Unix and refuses to overwrite an existing file.
3. Only after the file is written and synchronized does Hacienda stage a fresh 64-byte key and publish a keyring manifest that selects its new `KeyId` as active.
4. Restart Hacienda to use the new active ID. The previous keys remain in the OS credential store and are loaded as retired keys, so existing tokens remain revealable. New tokens use only the new active key.

The backup created during rotation includes the new active key, every retained key, and the local vault's opaque identity (no vault key or document content). Restore checks that identity before writing to the keyring to prevent applying keys to a different local vault. Keep both the file and passphrase outside the device and outside AI workspaces. A later rotation must produce a new backup; older backups do not contain keys created afterward. If backup creation, validation, or keyring publication fails, the UI reports the state and does not claim that recovery is available.

## Restore

Select the encrypted `.hckey` file and enter its passphrase. Hacienda verifies the envelope, decrypts and validates all key IDs and key sizes, then writes missing credential entries before publishing the manifest. Existing entries must match the backup exactly; active-key conflicts or different material cause a refusal. Restored keys are applied after restarting the client.

No selected file is reported as missing. A malformed envelope or checksum is reported as corrupt; an authentication failure is reported as an incorrect passphrase. The latter is indistinguishable from deliberate ciphertext modification when an attacker also recomputes the unkeyed format checksum, so treat a failed authentication as an untrusted backup. A missing OS key with existing local data never triggers key generation: restore requires a verified backup, and tokens are not claimed recoverable until the key material has been restored and loaded.

The legacy `local-full-pseudonym-key-v1` credential remains the `local` key ID. First rotation adds a new key and a manifest; it never replaces the legacy secret. Retired keys are retained indefinitely in this version because the app has no complete reference inventory with which to prove that a key is no longer needed.

This flow is not anti-rollback: restoring an older key backup can only be rejected when the current manifest already records a different active ID. Back up after each rotation and do not treat keyring persistence as a freshness guarantee. Recovery of the SQLite vault key is outside this issue and remains a separate limitation. The app opens that vault during startup, so if its separate key is also missing the client may fail before this recovery panel can be used.
