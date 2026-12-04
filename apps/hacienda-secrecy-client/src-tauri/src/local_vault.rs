//! Standalone v1 encrypted blob codec. No document flow calls this module yet.
#![allow(dead_code)]

use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};
#[cfg(unix)]
use std::{
    ffi::CString,
    fs::OpenOptions,
    os::fd::{AsRawFd, FromRawFd, RawFd},
    path::Path,
};
#[cfg(test)]
use std::{fs, path::PathBuf};
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"HACVBLB1";
const VERSION: u16 = 1;
const CHUNK_SIZE: usize = 64 * 1024;
// shortcut: v1 blobs stop at 64 GiB to bound nonce tracking; raise the cap with a bounded uniqueness scheme.
const MAX_CHUNKS: u64 = 1 << 20;
const MAX_FIELD: usize = 4096;
const MAX_NAME: usize = 128;
const NONCE_SIZE: usize = 24;
const TAG_SIZE: usize = 16;
// 30 fixed bytes + 1 blob type + 7 length-prefixed identity fields.
const MAX_HEADER_BYTES: usize = 30 + 1 + 7 * (2 + MAX_FIELD);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlobType {
    Original = 1,
    Catalog = 2,
    Map = 3,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlobIdentity<'a> {
    pub installation_id: &'a str,
    pub vault_id: &'a str,
    pub tenant: &'a str,
    pub document_ref: &'a str,
    pub version_ref: &'a str,
    pub key_id: &'a str,
    pub keyring_ref: &'a str,
    pub blob_type: BlobType,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or unauthenticated vault blob",
    )
}

/// Limit failures for the in-memory API carry only a fixed, non-sensitive label:
/// never the declared size, identity or any ciphertext/plaintext content.
fn limit_error(label: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, label)
}

fn fields(identity: &BlobIdentity<'_>) -> io::Result<Vec<u8>> {
    let mut bytes = vec![identity.blob_type as u8];
    for field in [
        identity.installation_id,
        identity.vault_id,
        identity.tenant,
        identity.document_ref,
        identity.version_ref,
        identity.key_id,
        identity.keyring_ref,
    ] {
        if field.is_empty() || field.len() > MAX_FIELD {
            return Err(invalid());
        }
        bytes.extend_from_slice(&(field.len() as u16).to_le_bytes());
        bytes.extend_from_slice(field.as_bytes());
    }
    Ok(bytes)
}

fn count_for(length: u64) -> io::Result<u64> {
    let count = if length == 0 {
        1
    } else {
        1 + (length - 1) / CHUNK_SIZE as u64
    };
    if count > MAX_CHUNKS {
        return Err(invalid());
    }
    Ok(count)
}

fn header(identity: &BlobIdentity<'_>, length: u64) -> io::Result<Vec<u8>> {
    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(&VERSION.to_le_bytes());
    bytes.extend_from_slice(&(CHUNK_SIZE as u32).to_le_bytes());
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&count_for(length)?.to_le_bytes());
    bytes.extend_from_slice(&fields(identity)?);
    Ok(bytes)
}

/// The single v1 header parser, shared by the file reader and the portable
/// in-memory reader. The reader position after this call is the start of records.
fn read_header<R: Read>(
    input: &mut R,
    expected: &BlobIdentity<'_>,
) -> io::Result<(Vec<u8>, u64, u64)> {
    let mut fixed = [0; 30];
    input.read_exact(&mut fixed).map_err(|_| invalid())?;
    if &fixed[..8] != MAGIC
        || u16::from_le_bytes([fixed[8], fixed[9]]) != VERSION
        || u32::from_le_bytes(fixed[10..14].try_into().unwrap()) != CHUNK_SIZE as u32
    {
        return Err(invalid());
    }
    let length = u64::from_le_bytes(fixed[14..22].try_into().unwrap());
    let count = u64::from_le_bytes(fixed[22..30].try_into().unwrap());
    if count != count_for(length)? {
        return Err(invalid());
    }
    let mut raw = fixed.to_vec();
    let mut kind = [0];
    input.read_exact(&mut kind).map_err(|_| invalid())?;
    raw.extend_from_slice(&kind);
    for _ in 0..7 {
        let mut size = [0; 2];
        input.read_exact(&mut size).map_err(|_| invalid())?;
        let size = u16::from_le_bytes(size) as usize;
        if size == 0 || size > MAX_FIELD {
            return Err(invalid());
        }
        raw.extend_from_slice(&(size as u16).to_le_bytes());
        let mut field = vec![0; size];
        input.read_exact(&mut field).map_err(|_| invalid())?;
        raw.extend_from_slice(&field);
    }
    if raw != header(expected, length)? {
        return Err(invalid());
    }
    Ok((raw, length, count))
}

fn chunk_len(length: u64, index: u64) -> usize {
    (length - index * CHUNK_SIZE as u64).min(CHUNK_SIZE as u64) as usize
}

fn aad(
    header: &[u8],
    identity: &BlobIdentity<'_>,
    index: u64,
    count: u64,
    size: usize,
) -> io::Result<Vec<u8>> {
    let mut aad = header.to_vec();
    aad.extend_from_slice(&fields(identity)?);
    aad.extend_from_slice(&index.to_le_bytes());
    aad.extend_from_slice(&count.to_le_bytes());
    aad.extend_from_slice(&(size as u32).to_le_bytes());
    Ok(aad)
}

/// Build the codec's AEAD from a caller-owned zeroizing key. The borrowed key is never
/// claimed to be erased here: the caller owns its lifetime and must drop it. This
/// function derives a private copy in a `Zeroizing` buffer so its own copy is wiped on
/// drop; the AEAD state itself is library-owned and is not guaranteed to be wiped.
fn new_cipher(key: &Zeroizing<[u8; 32]>) -> io::Result<XChaCha20Poly1305> {
    let local = Zeroizing::new(**key);
    XChaCha20Poly1305::new_from_slice(local.as_ref()).map_err(|_| invalid())
}

/// Shared record writer for the file and in-memory encoders: canonical header,
/// unique nonces, AAD and chunk framing are produced in exactly one place. The
/// source is consumed chunk by chunk into a zeroizing buffer.
fn encode_into<R: Read, W: Write>(
    header: &[u8],
    source: &mut R,
    length: u64,
    identity: &BlobIdentity<'_>,
    cipher: &XChaCha20Poly1305,
    output: &mut W,
) -> io::Result<()> {
    output.write_all(header)?;
    let count = count_for(length)?;
    let mut nonces = HashSet::new();
    for index in 0..count {
        let size = chunk_len(length, index);
        let mut plain = Zeroizing::new(vec![0; size]);
        source.read_exact(&mut plain)?;
        let mut nonce = [0; NONCE_SIZE];
        loop {
            getrandom::fill(&mut nonce)
                .map_err(|_| io::Error::other("random source unavailable"))?;
            if nonces.insert(nonce) {
                break;
            }
        }
        let associated = aad(header, identity, index, count, size)?;
        let encrypted = cipher
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &plain,
                    aad: &associated,
                },
            )
            .map_err(|_| invalid())?;
        output.write_all(&nonce)?;
        output.write_all(&encrypted)?;
    }
    Ok(())
}

/// Shared record reader for the file and in-memory decoders. Each chunk is
/// authenticated before it is handed to `emit`; a late failure therefore never
/// reaches a caller-visible destination.
fn decrypt_records<R: Read, F: FnMut(u64, &[u8]) -> io::Result<()>>(
    input: &mut R,
    header: &[u8],
    length: u64,
    count: u64,
    expected: &BlobIdentity<'_>,
    cipher: &XChaCha20Poly1305,
    mut emit: F,
) -> io::Result<()> {
    let mut nonces = HashSet::new();
    for index in 0..count {
        let size = chunk_len(length, index);
        let mut nonce = [0; NONCE_SIZE];
        input.read_exact(&mut nonce).map_err(|_| invalid())?;
        if !nonces.insert(nonce) {
            return Err(invalid());
        }
        let mut encrypted = vec![0; size + TAG_SIZE];
        input.read_exact(&mut encrypted).map_err(|_| invalid())?;
        let associated = aad(header, expected, index, count, size)?;
        let plain = Zeroizing::new(
            cipher
                .decrypt(
                    &XNonce::from(nonce),
                    Payload {
                        msg: &encrypted,
                        aad: &associated,
                    },
                )
                .map_err(|_| invalid())?,
        );
        if plain.len() != size {
            return Err(invalid());
        }
        emit(index, &plain)?;
    }
    Ok(())
}

/// A priori ciphertext ceiling: the largest possible canonical header plus one
/// nonce/tag pair per chunk, for at most `maximum_plaintext` plaintext bytes.
fn ciphertext_ceiling(maximum_plaintext: usize) -> io::Result<usize> {
    // A cap above the v1 format limit is equivalent to the format limit itself:
    // no valid v1 blob can carry more than MAX_CHUNKS chunks.
    let length = (maximum_plaintext as u64).min(MAX_CHUNKS * CHUNK_SIZE as u64);
    let bounded = length as usize;
    let chunks = count_for(length)? as usize;
    let overhead = chunks
        .checked_mul(NONCE_SIZE + TAG_SIZE)
        .ok_or_else(invalid)?;
    MAX_HEADER_BYTES
        .checked_add(bounded)
        .and_then(|bytes| bytes.checked_add(overhead))
        .ok_or_else(invalid)
}

/// Portable, file-independent v1 encoder. The framing is byte-compatible with
/// the file codec: any v1 reader accepts these bytes and vice versa. That does
/// NOT mean two encodings of the same plaintext are byte-identical: every chunk
/// draws a fresh random nonce, so repeat calls produce different ciphertext.
/// `maximum_plaintext` bounds the input and the derived chunk count
/// (`MAX_CHUNKS`) before any output buffer is reserved; the key is borrowed and
/// never erased here.
pub fn encode_blob(
    plaintext: &[u8],
    identity: &BlobIdentity<'_>,
    key: &Zeroizing<[u8; 32]>,
    maximum_plaintext: usize,
) -> io::Result<Vec<u8>> {
    if plaintext.len() > maximum_plaintext {
        return Err(limit_error("vault plaintext exceeds limit"));
    }
    let length = u64::try_from(plaintext.len()).map_err(|_| invalid())?;
    let count = count_for(length)?;
    let header = header(identity, length)?;
    let cipher = new_cipher(key)?;
    let overhead = (count as usize)
        .checked_mul(NONCE_SIZE + TAG_SIZE)
        .ok_or_else(invalid)?;
    let capacity = header
        .len()
        .checked_add(plaintext.len())
        .and_then(|bytes| bytes.checked_add(overhead))
        .ok_or_else(invalid)?;
    let mut output = Vec::new();
    output.try_reserve_exact(capacity).map_err(|_| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            "unable to allocate vault blob buffer",
        )
    })?;
    encode_into(
        &header,
        &mut io::Cursor::new(plaintext),
        length,
        identity,
        &cipher,
        &mut output,
    )?;
    Ok(output)
}

/// Portable, `VaultRoot`-independent v1 decoder. `blob` is an immutable snapshot
/// of the ciphertext owned by the caller. The ciphertext ceiling, declared chunk count,
/// exact frame length and plaintext ceiling are all checked before any
/// plaintext buffer is reserved. Plaintext lives only in `Zeroizing` buffers;
/// no plaintext file is created. `output` is swapped in only after every tag,
/// identity and EOF check succeeds, so a late failure leaves it unchanged.
pub fn decode_blob_into(
    blob: &[u8],
    expected: &BlobIdentity<'_>,
    key: &Zeroizing<[u8; 32]>,
    maximum_plaintext: usize,
    output: &mut Zeroizing<Vec<u8>>,
) -> io::Result<()> {
    if blob.len() > ciphertext_ceiling(maximum_plaintext)? {
        return Err(limit_error("vault ciphertext exceeds limit"));
    }
    let mut cursor = io::Cursor::new(blob);
    let (header, length, count) = read_header(&mut cursor, expected)?;
    let header_len = usize::try_from(cursor.position()).map_err(|_| invalid())?;
    let plaintext_len = usize::try_from(length).map_err(|_| invalid())?;
    let records_len = (count as usize)
        .checked_mul(NONCE_SIZE + TAG_SIZE)
        .ok_or_else(invalid)?;
    let expected_len = header_len
        .checked_add(plaintext_len)
        .and_then(|bytes| bytes.checked_add(records_len))
        .ok_or_else(invalid)?;
    if expected_len != blob.len() {
        return Err(invalid());
    }
    if plaintext_len > maximum_plaintext {
        return Err(limit_error("vault plaintext exceeds limit"));
    }

    let mut plaintext = Vec::new();
    plaintext.try_reserve_exact(plaintext_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            "unable to allocate vault plaintext buffer",
        )
    })?;
    plaintext.resize(plaintext_len, 0);
    let mut plaintext = Zeroizing::new(plaintext);

    let cipher = new_cipher(key)?;
    let mut offset = 0usize;
    decrypt_records(
        &mut cursor,
        &header,
        length,
        count,
        expected,
        &cipher,
        |_index, plain| {
            let target = plaintext
                .get_mut(offset..offset + plain.len())
                .ok_or_else(invalid)?;
            target.copy_from_slice(plain);
            offset += plain.len();
            Ok(())
        },
    )?;
    if offset != plaintext_len || cursor.position() as usize != blob.len() {
        return Err(invalid());
    }
    // The single plaintext hand-off; on every error path `plaintext` is wiped on drop.
    std::mem::swap(output, &mut plaintext);
    Ok(())
}

/// Read the plaintext length after authenticating the header through the first
/// chunk tag, without allocating or returning the complete plaintext.
pub fn authenticated_blob_len(
    blob: &[u8],
    expected: &BlobIdentity<'_>,
    key: &Zeroizing<[u8; 32]>,
    maximum_plaintext: usize,
) -> io::Result<usize> {
    if blob.len() > ciphertext_ceiling(maximum_plaintext)? {
        return Err(limit_error("vault ciphertext exceeds limit"));
    }
    let mut cursor = io::Cursor::new(blob);
    let (header, length, count) = read_header(&mut cursor, expected)?;
    let plaintext_len = usize::try_from(length).map_err(|_| invalid())?;
    if plaintext_len > maximum_plaintext {
        return Err(limit_error("vault plaintext exceeds limit"));
    }
    let size = chunk_len(length, 0);
    let mut nonce = [0; NONCE_SIZE];
    cursor.read_exact(&mut nonce).map_err(|_| invalid())?;
    let mut encrypted = vec![0; size + TAG_SIZE];
    cursor.read_exact(&mut encrypted).map_err(|_| invalid())?;
    let associated = aad(&header, expected, 0, count, size)?;
    let plaintext = Zeroizing::new(
        new_cipher(key)?
            .decrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &encrypted,
                    aad: &associated,
                },
            )
            .map_err(|_| invalid())?,
    );
    if plaintext.len() != size {
        return Err(invalid());
    }
    Ok(plaintext_len)
}

/// Opaque, single-component blob name: no separators, no `..`, no hidden names.
fn check_name(name: &str) -> io::Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_NAME
        || bytes[0] == b'.'
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(unix)]
fn c_name(name: &str) -> io::Result<CString> {
    CString::new(name).map_err(|_| invalid())
}

#[cfg(unix)]
fn openat_in(directory: RawFd, name: &str, flags: i32, mode: libc::mode_t) -> io::Result<File> {
    let name = c_name(name)?;
    // `openat`'s mode is a variadic argument, so Rust requires a 32-bit promoted
    // type. On Apple `mode_t` is `u16` and C's default argument promotion yields
    // `int`; elsewhere `mode_t` is `c_uint`. Passing the raw `mode_t` fails to
    // compile on Apple and is undefined behaviour for the variadic call.
    #[cfg(target_vendor = "apple")]
    let mode = mode as libc::c_int;
    #[cfg(not(target_vendor = "apple"))]
    let mode = mode as libc::c_uint;
    // SAFETY: `name` is a live NUL-terminated CString for the whole call and `directory`
    // is an owned directory descriptor held by the caller. The promoted `mode` has the
    // C variadic type for this target. openat returns either a new owned fd (>= 0) or
    // -1 with errno set.
    let fd = unsafe { libc::openat(directory, name.as_ptr(), flags, mode) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a valid, newly allocated, owned descriptor returned by openat.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn linkat_in(directory: RawFd, from: &str, to: &str) -> io::Result<()> {
    let from = c_name(from)?;
    let to = c_name(to)?;
    // SAFETY: both CStrings outlive the call and are NUL-terminated; `directory` is an
    // owned directory descriptor. linkat atomically creates `to` only when it is absent.
    let result = unsafe { libc::linkat(directory, from.as_ptr(), directory, to.as_ptr(), 0) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn unlinkat_in(directory: RawFd, name: &str) -> io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: `name` is a live NUL-terminated CString and `directory` is an owned fd.
    let result = unsafe { libc::unlinkat(directory, name.as_ptr(), 0) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn renameat_in(directory: RawFd, from: &str, to: &str) -> io::Result<()> {
    let from = c_name(from)?;
    let to = c_name(to)?;
    // SAFETY: both CStrings stay alive and NUL-terminated for the call, and `directory`
    // is an owned directory descriptor. renameat atomically swaps the two entries in
    // that directory; it replaces a symlink at `to` rather than following it, and it
    // returns either 0 or -1 with errno set.
    let result = unsafe { libc::renameat(directory, from.as_ptr(), directory, to.as_ptr()) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// An explicitly opened, private vault root. Blobs are addressed by opaque
/// single-component names against this pinned directory descriptor, never by a
/// caller-supplied `target.parent()`. Every operation uses an `*at` call on the pinned
/// descriptor with `O_NOFOLLOW`, so swapping the path on disk afterwards cannot redirect
/// it. Unix only; construction fails closed for symlinked or non-private roots.
#[derive(Debug)]
#[must_use]
pub struct VaultRoot {
    #[cfg(unix)]
    directory: File,
}

#[cfg(unix)]
impl VaultRoot {
    pub fn open(path: &Path) -> io::Result<Self> {
        let directory = open_directory(path)?;
        Ok(Self { directory })
    }
}

#[cfg(unix)]
fn open_directory(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    if directory.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "vault directory is not private",
        ));
    }
    Ok(directory)
}

/// Pre-flight type check for a mutable target, run as late as possible (immediately
/// before `renameat`) to keep the race window small. The vault root is private and was
/// pinned at open, so only a writer already inside the vault could swap the entry in
/// that window. Even then, `renameat` replaces the directory entry itself and never
/// follows a symlink, so this check cannot be turned into a write-through to another
/// path. It refuses symlinks (`O_NOFOLLOW` yields `ELOOP`), FIFOs/devices
/// (`O_NONBLOCK` avoids stalling the open) and directories via the regular-file test;
/// any other open/metadata error fails closed. A missing target is allowed: the atomic
/// rename then installs the first generation just as it installs a replacement.
#[cfg(unix)]
fn check_replace_target(vault: &VaultRoot, name: &str) -> io::Result<()> {
    check_name(name)?;
    match openat_in(
        vault.directory.as_raw_fd(),
        name,
        libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    ) {
        Ok(target) => {
            if !target.metadata()?.file_type().is_file() {
                return Err(invalid());
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => Err(invalid()),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
struct Temporary {
    directory: File,
    name: String,
    linked: bool,
}

#[cfg(unix)]
impl Temporary {
    fn unlink(&mut self) -> io::Result<()> {
        unlinkat_in(self.directory.as_raw_fd(), &self.name)?;
        self.linked = false;
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for Temporary {
    fn drop(&mut self) {
        if self.linked {
            let _ = unlinkat_in(self.directory.as_raw_fd(), &self.name);
        }
    }
}

#[cfg(unix)]
fn private_temp(vault: &VaultRoot, name: &str) -> io::Result<(Temporary, File)> {
    check_name(name)?;
    for _ in 0..8 {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| io::Error::other("random source unavailable"))?;
        let temp_name = format!(".{}.{}.tmp", name, u128::from_le_bytes(random));
        let flags =
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        match openat_in(vault.directory.as_raw_fd(), &temp_name, flags, 0o600) {
            Ok(file) => {
                let directory = vault.directory.try_clone()?;
                return Ok((
                    Temporary {
                        directory,
                        name: temp_name,
                        linked: true,
                    },
                    file,
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "temporary name collision",
    ))
}

/// Encrypt `source` into a fresh private temporary entry in the pinned root and
/// fsync that file. Shared by immutable publication and atomic replacement so both
/// commit paths start from the same staged, durable bytes. Any failure before the
/// caller commits leaves no entry behind via `Temporary::drop`.
#[cfg(unix)]
fn stage_encrypted_blob<R: Read + Seek>(
    vault: &VaultRoot,
    name: &str,
    source: &mut R,
    identity: &BlobIdentity<'_>,
    key: &Zeroizing<[u8; 32]>,
) -> io::Result<Temporary> {
    check_name(name)?;
    let start = source.stream_position()?;
    let end = source.seek(SeekFrom::End(0))?;
    source.seek(SeekFrom::Start(start))?;
    let length = end.checked_sub(start).ok_or_else(invalid)?;
    let header = header(identity, length)?;
    let cipher = new_cipher(key)?;
    let (temporary, mut output) = private_temp(vault, name)?;
    encode_into(&header, source, length, identity, &cipher, &mut output)?;
    // fsync the file *before* either commit primitive makes its name visible.
    output.sync_all()?;
    drop(output);
    Ok(temporary)
}

#[derive(Debug)]
#[must_use]
pub enum PublishOutcome {
    Durable,
    /// The target was hard-linked and is visible to other processes, but finalization
    /// (directory sync and temporary-file cleanup) failed. Never retry `write_blob` as
    /// if nothing had been published: verify or reconcile the existing immutable target
    /// first, otherwise the caller can duplicate or overwrite a published blob.
    PublishedWithFinalizationError(io::Error),
}

#[cfg(unix)]
fn publish_blob(
    vault: &VaultRoot,
    mut temporary: Temporary,
    name: &str,
    mut sync_directory: impl FnMut() -> io::Result<()>,
) -> io::Result<PublishOutcome> {
    linkat_in(vault.directory.as_raw_fd(), &temporary.name, name)?; // Atomic create-only promotion in the pinned root.
    let finalization = sync_directory()
        .and_then(|()| temporary.unlink())
        .and_then(|()| sync_directory());
    Ok(match finalization {
        Ok(()) => PublishOutcome::Durable,
        Err(error) => PublishOutcome::PublishedWithFinalizationError(error),
    })
}

/// Publish an immutable encrypted blob in an explicit private vault root under an
/// opaque name. The caller supplies a separately owned zeroizing 32-byte vault key;
/// this function does not erase the borrowed key.
/// `Err` means this call did not publish a target. A finalization error after linking
/// is returned in `PublishOutcome::PublishedWithFinalizationError`: the target already
/// exists and must be treated as published even though durability is unconfirmed.
/// Unix only; other platforms fail closed.
pub fn write_blob<R: Read + Seek>(
    vault: &VaultRoot,
    name: &str,
    source: &mut R,
    identity: &BlobIdentity<'_>,
    key: &Zeroizing<[u8; 32]>,
) -> io::Result<PublishOutcome> {
    // shortcut: durable no-clobber publication is implemented only on Unix; add a proven Windows path before enabling it there.
    #[cfg(not(unix))]
    {
        let _ = (vault, name, source, identity, key);
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "durable blob publication is unavailable on this platform",
        ));
    }
    #[cfg(unix)]
    {
        let temporary = stage_encrypted_blob(vault, name, source, identity, key)?;
        publish_blob(vault, temporary, name, || vault.directory.sync_all())
    }
}

/// Outcome of an atomic replacement. Distinct from `PublishOutcome`: a replacement
/// is allowed to clobber an existing name, while immutable blobs stay create-only.
#[derive(Debug)]
#[must_use]
pub enum ReplaceOutcome {
    /// The new blob was installed by `renameat` and the directory was fsynced.
    Durable,
    /// `renameat` already installed the new blob at the target name: readers see the
    /// new generation and the old one is gone, but the directory fsync after the
    /// rename failed. Durability across a crash is therefore unconfirmed. Never retry
    /// as if nothing had happened; verify or reconcile the installed blob first.
    ReplacedWithFinalizationError(io::Error),
}

#[cfg(unix)]
fn replace_prepared(
    vault: &VaultRoot,
    name: &str,
    mut temporary: Temporary,
    mut sync_directory: impl FnMut() -> io::Result<()>,
) -> io::Result<ReplaceOutcome> {
    // Check as late as possible, after the private file is complete and fsynced.
    check_replace_target(vault, name)?;
    renameat_in(vault.directory.as_raw_fd(), &temporary.name, name)?;
    // The rename consumed the temporary name; Drop must not try to unlink it.
    temporary.linked = false;
    Ok(match sync_directory() {
        Ok(()) => ReplaceOutcome::Durable,
        Err(error) => ReplaceOutcome::ReplacedWithFinalizationError(error),
    })
}

/// Atomically replace an encrypted blob or pointer at `name` in an explicit private
/// vault root, reusing the same private staged write and pinned-root/name checks as
/// `write_blob`. A missing target is installed; an existing regular-file target is
/// replaced in one `renameat`. The file is fsynced before the rename and the directory
/// is fsynced after it. Symlinks, FIFOs, devices and directories at the target are
/// refused; other platforms fail closed.
///
/// `Err` means no replacement was committed (staging, target check or rename failed).
/// `ReplaceOutcome::ReplacedWithFinalizationError` means the rename *did* happen and
/// the new blob is already visible, with only the final directory fsync unconfirmed.
///
/// Scope boundary: this is only a single-name atomic commit mechanism. It does NOT
/// prevent rollback to an older vault/head; monotone anchoring is a separate and
/// still-required mechanism. Callers must not treat this as a catalogue/pipeline
/// commit or derive ordering guarantees from it.
pub fn replace_blob<R: Read + Seek>(
    vault: &VaultRoot,
    name: &str,
    source: &mut R,
    identity: &BlobIdentity<'_>,
    key: &Zeroizing<[u8; 32]>,
) -> io::Result<ReplaceOutcome> {
    // shortcut: durable no-clobber publication is implemented only on Unix; add a proven Windows path before enabling it there.
    #[cfg(not(unix))]
    {
        let _ = (vault, name, source, identity, key);
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "durable blob replacement is unavailable on this platform",
        ));
    }
    #[cfg(unix)]
    {
        let temporary = stage_encrypted_blob(vault, name, source, identity, key)?;
        replace_prepared(vault, name, temporary, || vault.directory.sync_all())
    }
}

/// Validate an opaque blob inside an explicit vault root before writing plaintext to
/// `output`. The borrowed zeroizing key is caller-owned and is not erased here.
///
/// Each chunk is decrypted one at a time into a private, already-unlinked temporary
/// sink. Nothing reaches `output` until every chunk, every authentication tag and the
/// end-of-file check have succeeded, so a late validation failure (including a corrupt
/// final chunk) leaves `output` byte-for-byte unchanged. Memory stays bounded to one
/// chunk plus one ciphertext buffer; the whole document is never loaded at once. The
/// sink has no directory entry and is removed on every exit path. Staging requires a
/// writable vault root. I/O errors during the final copy can leave `output` partial.
pub fn read_blob<W: Write>(
    vault: &VaultRoot,
    name: &str,
    output: &mut W,
    expected: &BlobIdentity<'_>,
    key: &Zeroizing<[u8; 32]>,
) -> io::Result<()> {
    #[cfg(not(unix))]
    {
        let _ = (vault, name, output, expected, key);
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "vault blob opening is unavailable on this platform",
        ));
    }
    #[cfg(unix)]
    {
        check_name(name)?;
        let mut input = openat_in(
            vault.directory.as_raw_fd(),
            name,
            // O_NONBLOCK keeps a hostile FIFO from stalling the open before the
            // regular-file check below; it is a no-op for regular files.
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )?;
        if !input.metadata()?.file_type().is_file() {
            return Err(invalid());
        }
        let (header, length, count) = read_header(&mut input, expected)?;
        let cipher = new_cipher(key)?;
        let (mut temporary, mut staged) = private_temp(vault, name)?;
        temporary.unlink()?;
        decrypt_records(
            &mut input,
            &header,
            length,
            count,
            expected,
            &cipher,
            |_index, plain| staged.write_all(plain),
        )?;
        let mut trailing = [0];
        if input.read(&mut trailing)? != 0 {
            return Err(invalid());
        }
        staged.rewind()?;
        let mut plain = Zeroizing::new(vec![0; CHUNK_SIZE]);
        for index in 0..count {
            let chunk = &mut plain[..chunk_len(length, index)];
            staged.read_exact(chunk)?;
            output.write_all(chunk)?;
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn identity() -> BlobIdentity<'static> {
        BlobIdentity {
            installation_id: "install-a",
            vault_id: "vault-a",
            tenant: "tenant-a",
            document_ref: "doc-a",
            version_ref: "version-a",
            key_id: "key-a",
            keyring_ref: "keyring-a",
            blob_type: BlobType::Original,
        }
    }

    fn key() -> Zeroizing<[u8; 32]> {
        Zeroizing::new([7; 32])
    }

    fn case() -> (PathBuf, VaultRoot, &'static str) {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("hacienda-vault-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let vault = VaultRoot::open(&root).unwrap();
        (root, vault, "blob")
    }

    fn write_test_blob(vault: &VaultRoot, name: &str, content: impl AsRef<[u8]>) {
        let outcome =
            write_blob(vault, name, &mut Cursor::new(content), &identity(), &key()).unwrap();
        assert!(matches!(outcome, PublishOutcome::Durable), "{outcome:?}");
    }

    #[test]
    fn round_trip_empty_boundaries_and_multiple_chunks() {
        for size in [
            0,
            1,
            CHUNK_SIZE - 1,
            CHUNK_SIZE,
            CHUNK_SIZE + 1,
            CHUNK_SIZE * 3 + 7,
        ] {
            let (root, vault, name) = case();
            let content = vec![0x5a; size];
            write_test_blob(&vault, name, &content);
            let mut clear = Vec::new();
            read_blob(&vault, name, &mut clear, &identity(), &key()).unwrap();
            assert_eq!(clear, content);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn wrong_key_or_identity_never_writes_unauthenticated_chunk() {
        let (root, vault, name) = case();
        write_test_blob(&vault, name, b"synthetic");
        let mut clear = Vec::new();
        assert!(read_blob(
            &vault,
            name,
            &mut clear,
            &identity(),
            &Zeroizing::new([8; 32])
        )
        .is_err());
        assert!(clear.is_empty());
        let mut changed = identity();
        changed.tenant = "tenant-b";
        assert!(read_blob(&vault, name, &mut clear, &changed, &key()).is_err());
        assert!(clear.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_corruption_truncation_and_trailing_bytes() {
        let (root, vault, name) = case();
        let path = root.join(name);
        write_test_blob(&vault, name, vec![3; CHUNK_SIZE + 9]);
        let original = fs::read(&path).unwrap();
        for (field, changed_at) in [
            ("magic", 0),
            ("format version", 8),
            ("chunk size", 10),
            ("blob length", 14),
            ("chunk count", 22),
            ("blob type", 30),
            ("final tag", original.len() - 1),
        ] {
            let mut damaged = original.clone();
            damaged[changed_at] ^= 1;
            fs::write(&path, damaged).unwrap();
            assert_eq!(
                read_blob(&vault, name, &mut Vec::new(), &identity(), &key())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData,
                "changed {field}"
            );
        }
        for length in [0, 30, original.len() - 1, original.len() - 9 - 16 - 24] {
            fs::write(&path, &original[..length]).unwrap();
            assert!(read_blob(&vault, name, &mut Vec::new(), &identity(), &key()).is_err());
        }
        let mut extra = original;
        extra.push(0);
        fs::write(&path, extra).unwrap();
        assert!(read_blob(&vault, name, &mut Vec::new(), &identity(), &key()).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_changed_header_with_original_tags() {
        let (root, vault, name) = case();
        let path = root.join(name);
        let content = b"synthetic";
        write_test_blob(&vault, name, content);
        let original = fs::read(&path).unwrap();
        let mut changed_identity = identity();
        changed_identity.document_ref = "doc-b";
        let mut changed_header = header(&changed_identity, content.len() as u64).unwrap();
        changed_header.extend_from_slice(&original[changed_header.len()..]);
        fs::write(&path, changed_header).unwrap();
        read_header(&mut File::open(&path).unwrap(), &changed_identity).unwrap();

        let mut clear = b"existing output".to_vec();
        assert_eq!(
            read_blob(&vault, name, &mut clear, &changed_identity, &key())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData,
        );
        assert_eq!(clear, b"existing output");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn late_validation_failures_leave_existing_output_unchanged() {
        let (root, vault, name) = case();
        let path = root.join(name);
        write_test_blob(&vault, name, vec![3; CHUNK_SIZE + 1]);
        let original = fs::read(&path).unwrap();
        let mut corrupt_tag = original.clone();
        *corrupt_tag.last_mut().unwrap() ^= 1;
        let mut trailing = original.clone();
        trailing.push(0);
        for damaged in [&corrupt_tag[..], &original[..original.len() - 1], &trailing] {
            fs::write(&path, damaged).unwrap();
            let mut clear = b"existing output".to_vec();
            assert_eq!(
                read_blob(&vault, name, &mut clear, &identity(), &key())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData,
            );
            assert!(clear == b"existing output", "output length {}", clear.len());
            assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn last_chunk_ciphertext_corruption_leaves_existing_output_unchanged() {
        let (root, vault, name) = case();
        let path = root.join(name);
        let content = vec![0x3c; CHUNK_SIZE * 2 + 17]; // three chunks
        write_test_blob(&vault, name, &content);
        let header_len = header(&identity(), content.len() as u64).unwrap().len();
        let record = 24 + CHUNK_SIZE + 16;
        let last = header_len + 2 * record;

        let mut damaged = fs::read(&path).unwrap();
        damaged[last + 24 + 7] ^= 1; // last chunk's ciphertext, tag left intact
        fs::write(&path, damaged).unwrap();

        let mut clear = b"pre-existing clear output".to_vec();
        assert_eq!(
            read_blob(&vault, name, &mut clear, &identity(), &key())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData,
        );
        assert_eq!(clear, b"pre-existing clear output");
        assert_eq!(
            fs::read_dir(&root).unwrap().count(),
            1,
            "temporary sink left behind"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn altered_version_and_header_leave_existing_output_unchanged() {
        let (root, vault, name) = case();
        let path = root.join(name);
        write_test_blob(&vault, name, vec![0x2d; CHUNK_SIZE + 5]);
        let original = fs::read(&path).unwrap();

        for (field, changed_at) in [("format version", 8), ("installation_id in header", 33)] {
            let mut damaged = original.clone();
            damaged[changed_at] ^= 1;
            fs::write(&path, damaged).unwrap();
            let mut clear = b"pre-existing clear output".to_vec();
            assert_eq!(
                read_blob(&vault, name, &mut clear, &identity(), &key())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData,
                "changed {field}"
            );
            assert_eq!(clear, b"pre-existing clear output", "changed {field}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_reordered_chunks() {
        let (root, vault, name) = case();
        let path = root.join(name);
        write_test_blob(&vault, name, vec![3; CHUNK_SIZE * 2]);
        let mut bytes = fs::read(&path).unwrap();
        let offset = header(&identity(), (CHUNK_SIZE * 2) as u64).unwrap().len();
        let record = 24 + CHUNK_SIZE + 16;
        let original = bytes.clone();
        bytes[offset..offset + record]
            .copy_from_slice(&original[offset + record..offset + 2 * record]);
        bytes[offset + record..offset + 2 * record]
            .copy_from_slice(&original[offset..offset + record]);
        fs::write(&path, bytes).unwrap();
        let mut clear = b"pre-existing clear output".to_vec();
        assert_eq!(
            read_blob(&vault, name, &mut clear, &identity(), &key())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData,
        );
        assert_eq!(
            clear, b"pre-existing clear output",
            "AAD index binding failed"
        );
        fs::remove_dir_all(root).unwrap();
    }

    struct FailingSource {
        source: Cursor<Vec<u8>>,
        reads: usize,
    }
    impl Read for FailingSource {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if self.reads > 0 {
                return Err(io::Error::other("synthetic read failure"));
            }
            self.reads += 1;
            self.source.read(bytes)
        }
    }
    impl Seek for FailingSource {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.source.seek(pos)
        }
    }

    #[test]
    fn existing_target_and_failed_input_leave_final_untouched() {
        let (root, vault, name) = case();
        let path = root.join(name);
        fs::write(&path, b"existing ciphertext").unwrap();
        assert_eq!(
            write_blob(
                &vault,
                name,
                &mut Cursor::new(b"replacement"),
                &identity(),
                &key()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path).unwrap(), b"existing ciphertext");
        fs::remove_file(&path).unwrap();
        assert!(write_blob(
            &vault,
            name,
            &mut FailingSource {
                source: Cursor::new(vec![1; CHUNK_SIZE + 1]),
                reads: 0,
            },
            &identity(),
            &key()
        )
        .is_err());
        assert!(!path.exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_sync_failure_reports_already_published_target() {
        for fail_on in [1, 2] {
            let (root, vault, name) = case();
            let path = root.join(name);
            let (temporary, mut file) = private_temp(&vault, name).unwrap();
            file.write_all(b"synthetic ciphertext").unwrap();
            drop(file);

            let mut syncs = 0;
            let outcome = publish_blob(&vault, temporary, name, || {
                syncs += 1;
                if syncs == fail_on {
                    Err(io::Error::other("synthetic directory sync failure"))
                } else {
                    Ok(())
                }
            })
            .unwrap();

            assert!(matches!(
                outcome,
                PublishOutcome::PublishedWithFinalizationError(error)
                    if error.to_string() == "synthetic directory sync failure"
            ));
            assert_eq!(syncs, fail_on);
            assert_eq!(fs::read(&path).unwrap(), b"synthetic ciphertext");
            assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn atomic_replacement_updates_blob_and_keeps_immutable_publication_create_only() {
        let (root, vault, name) = case();
        write_test_blob(&vault, name, b"first generation");
        let path = root.join(name);
        let original = fs::read(&path).unwrap();

        // Multi-chunk replacement exercises the same private staged write as publication.
        let replacement = vec![0x7e; CHUNK_SIZE + 11];
        let outcome = replace_blob(
            &vault,
            name,
            &mut Cursor::new(replacement.as_slice()),
            &identity(),
            &key(),
        )
        .unwrap();
        assert!(matches!(outcome, ReplaceOutcome::Durable), "{outcome:?}");

        let mut clear = Vec::new();
        read_blob(&vault, name, &mut clear, &identity(), &key()).unwrap();
        assert_eq!(clear, replacement);
        assert_ne!(fs::read(&path).unwrap(), original);
        assert_eq!(
            fs::read_dir(&root).unwrap().count(),
            1,
            "temporary entry left behind"
        );

        // The immutable path must still refuse to clobber the replaced target.
        assert_eq!(
            write_blob(
                &vault,
                name,
                &mut Cursor::new(b"clobber"),
                &identity(),
                &key()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::AlreadyExists
        );
        clear.clear();
        read_blob(&vault, name, &mut clear, &identity(), &key()).unwrap();
        assert_eq!(clear, replacement);

        // The primitive also installs a first generation when the pointer is absent.
        let pointer = "pointer";
        let outcome = replace_blob(
            &vault,
            pointer,
            &mut Cursor::new(b"head-a"),
            &identity(),
            &key(),
        )
        .unwrap();
        assert!(matches!(outcome, ReplaceOutcome::Durable), "{outcome:?}");
        clear.clear();
        read_blob(&vault, pointer, &mut clear, &identity(), &key()).unwrap();
        assert_eq!(clear, b"head-a");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_sync_failure_after_rename_reports_published_replacement() {
        let (root, vault, name) = case();
        write_test_blob(&vault, name, b"old generation");

        // Stage the same way `replace_blob` does, then inject only the directory sync.
        let temporary = stage_encrypted_blob(
            &vault,
            name,
            &mut Cursor::new(b"new generation"),
            &identity(),
            &key(),
        )
        .unwrap();
        let mut syncs = 0;
        let outcome = replace_prepared(&vault, name, temporary, || {
            syncs += 1;
            Err(io::Error::other("synthetic directory sync failure"))
        })
        .unwrap();

        assert!(
            matches!(
                &outcome,
                ReplaceOutcome::ReplacedWithFinalizationError(error)
                    if error.to_string() == "synthetic directory sync failure"
            ),
            "{outcome:?}"
        );
        assert_eq!(syncs, 1, "replacement has one post-rename directory sync");

        // The rename already committed: the new blob is readable and no temp remains.
        let mut clear = Vec::new();
        read_blob(&vault, name, &mut clear, &identity(), &key()).unwrap();
        assert_eq!(clear, b"new generation");
        assert_eq!(
            fs::read_dir(&root).unwrap().count(),
            1,
            "temporary entry left behind"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_replacement_targets_are_refused_without_renaming() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{symlink, FileTypeExt};

        // A symlink target is refused; neither the link nor its referent is touched.
        let (root, vault, name) = case();
        let actual = "actual";
        write_test_blob(&vault, actual, b"original");
        symlink(root.join(actual), root.join(name)).unwrap();
        assert_eq!(
            replace_blob(
                &vault,
                name,
                &mut Cursor::new(b"replacement"),
                &identity(),
                &key()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(fs::symlink_metadata(root.join(name))
            .unwrap()
            .file_type()
            .is_symlink());
        let mut clear = Vec::new();
        read_blob(&vault, actual, &mut clear, &identity(), &key()).unwrap();
        assert_eq!(clear, b"original");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();

        // A FIFO cannot stall the check and is refused as a non-regular target.
        let (root, vault, name) = case();
        let path = root.join(name);
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a live NUL-terminated path and `root` is a private test dir.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert_eq!(
            replace_blob(
                &vault,
                name,
                &mut Cursor::new(b"replacement"),
                &identity(),
                &key()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_fifo());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();

        // A directory target and an escaping name fail closed as well.
        let (root, vault, name) = case();
        fs::create_dir(root.join(name)).unwrap();
        assert_eq!(
            replace_blob(
                &vault,
                name,
                &mut Cursor::new(b"replacement"),
                &identity(),
                &key()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(root.join(name).is_dir());
        assert_eq!(
            replace_blob(
                &vault,
                "../escape",
                &mut Cursor::new(b"replacement"),
                &identity(),
                &key()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn symlinks_are_refused() {
        use std::os::unix::fs::symlink;
        let (root, vault, name) = case();
        let actual = "actual";
        write_test_blob(&vault, actual, b"synthetic");
        symlink(root.join(actual), root.join(name)).unwrap();
        assert!(read_blob(&vault, name, &mut Vec::new(), &identity(), &key()).is_err());
        assert_eq!(
            write_blob(
                &vault,
                name,
                &mut Cursor::new(b"replacement"),
                &identity(),
                &key()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::AlreadyExists
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn non_regular_target_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let (root, vault, name) = case();
        let path = root.join(name);
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a live NUL-terminated path and `root` is a private test dir.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert_eq!(
            read_blob(&vault, name, &mut Vec::new(), &identity(), &key())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn public_directory_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (root, _vault, _) = case();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            VaultRoot::open(&root).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_non_opaque_and_escaping_names() {
        let (root, vault, _) = case();
        let long = "x".repeat(MAX_NAME + 1);
        for name in [
            "",
            "..",
            ".hidden",
            "../escape",
            "a/b",
            "a\\b",
            "a\0b",
            "a b",
            &long,
        ] {
            assert_eq!(
                write_blob(
                    &vault,
                    name,
                    &mut Cursor::new(b"synthetic"),
                    &identity(),
                    &key()
                )
                .unwrap_err()
                .kind(),
                io::ErrorKind::InvalidData,
                "name {name:?}"
            );
            assert_eq!(
                read_blob(&vault, name, &mut Vec::new(), &identity(), &key())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData,
                "name {name:?}"
            );
        }
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn symlinked_root_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (root, _vault, _) = case();
        let actual = root.join("private-actual");
        fs::create_dir(&actual).unwrap();
        fs::set_permissions(&actual, fs::Permissions::from_mode(0o700)).unwrap();
        let linked = root.join("vault-link");
        std::os::unix::fs::symlink(&actual, &linked).unwrap();
        assert!(VaultRoot::open(&linked).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn root_handle_stays_anchored_if_path_is_moved() {
        let (root, vault, name) = case();
        write_test_blob(&vault, name, b"anchored plaintext");
        let moved = root.with_extension("moved");
        fs::rename(&root, &moved).unwrap();
        let mut clear = Vec::new();
        read_blob(&vault, name, &mut clear, &identity(), &key()).unwrap();
        assert_eq!(clear, b"anchored plaintext");
        fs::remove_dir_all(moved).unwrap();
    }

    // Test vector from draft-irtf-cfrg-xchacha Appendix A.1 (via the locally pinned
    // chacha20poly1305 crate's own suite). It proves our AEAD construction/key wrapper
    // matches the published vector; it is not a claim about our blob framing. The
    // remaining interoperability test is a full v1 blob cross-check against libsodium's
    // crypto_aead_xchacha20poly1305_ietf_encrypt with the same canonical header/AAD;
    // it is not done here because no libsodium binding is vendored in this crate.
    const VECTOR_KEY: &[u8; 32] = &[
        0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e,
        0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9d,
        0x9e, 0x9f,
    ];
    const VECTOR_NONCE: &[u8; 24] = &[
        0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x4b, 0x4c, 0x4d, 0x4e,
        0x4f, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57,
    ];
    const VECTOR_AAD: &[u8; 12] = &[
        0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
    ];
    const VECTOR_PLAINTEXT: &[u8] = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
    const VECTOR_CIPHERTEXT: &[u8] = &[
        0xbd, 0x6d, 0x17, 0x9d, 0x3e, 0x83, 0xd4, 0x3b, 0x95, 0x76, 0x57, 0x94, 0x93, 0xc0, 0xe9,
        0x39, 0x57, 0x2a, 0x17, 0x00, 0x25, 0x2b, 0xfa, 0xcc, 0xbe, 0xd2, 0x90, 0x2c, 0x21, 0x39,
        0x6c, 0xbb, 0x73, 0x1c, 0x7f, 0x1b, 0x0b, 0x4a, 0xa6, 0x44, 0x0b, 0xf3, 0xa8, 0x2f, 0x4e,
        0xda, 0x7e, 0x39, 0xae, 0x64, 0xc6, 0x70, 0x8c, 0x54, 0xc2, 0x16, 0xcb, 0x96, 0xb7, 0x2e,
        0x12, 0x13, 0xb4, 0x52, 0x2f, 0x8c, 0x9b, 0xa4, 0x0d, 0xb5, 0xd9, 0x45, 0xb1, 0x1b, 0x69,
        0xb9, 0x82, 0xc1, 0xbb, 0x9e, 0x3f, 0x3f, 0xac, 0x2b, 0xc3, 0x69, 0x48, 0x8f, 0x76, 0xb2,
        0x38, 0x35, 0x65, 0xd3, 0xff, 0xf9, 0x21, 0xf9, 0x66, 0x4c, 0x97, 0x63, 0x7d, 0xa9, 0x76,
        0x88, 0x12, 0xf6, 0x15, 0xc6, 0x8b, 0x13, 0xb5, 0x2e,
    ];
    const VECTOR_TAG: &[u8; 16] = &[
        0xc0, 0x87, 0x59, 0x24, 0xc1, 0xc7, 0x98, 0x79, 0x47, 0xde, 0xaf, 0xd8, 0x78, 0x0a, 0xcf,
        0x49,
    ];

    #[test]
    fn official_xchacha20poly1305_vector() {
        let cipher = new_cipher(&Zeroizing::new(*VECTOR_KEY)).unwrap();
        let nonce = XNonce::from(*VECTOR_NONCE);
        let mut expected = Vec::from(VECTOR_CIPHERTEXT);
        expected.extend_from_slice(VECTOR_TAG);
        assert_eq!(
            cipher
                .encrypt(
                    &nonce,
                    Payload {
                        msg: VECTOR_PLAINTEXT,
                        aad: VECTOR_AAD,
                    }
                )
                .unwrap(),
            expected
        );
        assert_eq!(
            cipher
                .decrypt(
                    &nonce,
                    Payload {
                        msg: &expected,
                        aad: VECTOR_AAD,
                    }
                )
                .unwrap(),
            VECTOR_PLAINTEXT
        );
    }

    fn manual_fields(identity: &BlobIdentity<'_>) -> Vec<u8> {
        let mut bytes = vec![identity.blob_type as u8];
        for field in [
            identity.installation_id,
            identity.vault_id,
            identity.tenant,
            identity.document_ref,
            identity.version_ref,
            identity.key_id,
            identity.keyring_ref,
        ] {
            bytes.extend_from_slice(&(field.len() as u16).to_le_bytes());
            bytes.extend_from_slice(field.as_bytes());
        }
        bytes
    }

    /// Encode a one-chunk blob without calling `header`, `aad` or `write_blob`, so the
    /// reader is checked against an independently produced layout. `version` and the
    /// AAD triple may be overridden to make negative cases with a still-parseable header.
    fn manual_blob(
        identity: &BlobIdentity<'_>,
        version: u16,
        plaintext: &[u8],
        aad_triple: Option<(u64, u64, u32)>,
    ) -> Vec<u8> {
        let length = plaintext.len() as u64;
        let count: u64 = 1;
        let fields = manual_fields(identity);
        let mut blob = Vec::new();
        blob.extend_from_slice(MAGIC);
        blob.extend_from_slice(&version.to_le_bytes());
        blob.extend_from_slice(&(CHUNK_SIZE as u32).to_le_bytes());
        blob.extend_from_slice(&length.to_le_bytes());
        blob.extend_from_slice(&count.to_le_bytes());
        blob.extend_from_slice(&fields);

        let (index, blob_count, size) = aad_triple.unwrap_or((0, count, plaintext.len() as u32));
        let mut associated = blob.clone();
        associated.extend_from_slice(&fields);
        associated.extend_from_slice(&index.to_le_bytes());
        associated.extend_from_slice(&blob_count.to_le_bytes());
        associated.extend_from_slice(&size.to_le_bytes());

        let cipher = new_cipher(&key()).unwrap();
        let nonce = [0xa5; 24];
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(
            &cipher
                .encrypt(
                    &XNonce::from(nonce),
                    Payload {
                        msg: plaintext,
                        aad: &associated,
                    },
                )
                .unwrap(),
        );
        blob
    }

    #[test]
    fn independent_blob_encoding_and_aad_version_rejections() {
        let (root, vault, name) = case();
        let path = root.join(name);
        let message = b"independent synthetic plaintext";

        fs::write(&path, manual_blob(&identity(), VERSION, message, None)).unwrap();
        let mut clear = Vec::new();
        read_blob(&vault, name, &mut clear, &identity(), &key()).unwrap();
        assert_eq!(clear, message.as_slice());

        for (label, blob) in [
            (
                "format version",
                manual_blob(&identity(), VERSION + 1, message, None),
            ),
            (
                "AAD chunk index",
                manual_blob(
                    &identity(),
                    VERSION,
                    message,
                    Some((1, 1, message.len() as u32)),
                ),
            ),
            (
                "AAD chunk count",
                manual_blob(
                    &identity(),
                    VERSION,
                    message,
                    Some((0, 2, message.len() as u32)),
                ),
            ),
            (
                "AAD chunk size",
                manual_blob(
                    &identity(),
                    VERSION,
                    message,
                    Some((0, 1, message.len() as u32 + 1)),
                ),
            ),
        ] {
            fs::write(&path, blob).unwrap();
            let mut clear = b"pre-existing clear output".to_vec();
            assert_eq!(
                read_blob(&vault, name, &mut clear, &identity(), &key())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData,
                "{label}"
            );
            assert_eq!(clear, b"pre-existing clear output", "{label}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn portable_codec_is_byte_compatible_with_the_file_codec() {
        // Cross-reader compatibility, not byte equality of two fresh encodings:
        // nonces are random, so the same input never yields the same bytes twice.
        let (root, vault, name) = case();
        let path = root.join(name);
        let content = vec![0x5a; CHUNK_SIZE * 2 + 17];
        let ceiling = 4 * CHUNK_SIZE;

        // In-memory encoder bytes are accepted verbatim by the file reader.
        let memory_blob = encode_blob(&content, &identity(), &key(), ceiling).unwrap();
        fs::write(&path, &memory_blob).unwrap();
        let mut clear = Vec::new();
        read_blob(&vault, name, &mut clear, &identity(), &key()).unwrap();
        assert_eq!(clear, content);

        // File encoder bytes are accepted verbatim by the in-memory decoder.
        write_test_blob(&vault, "file-blob", &content);
        let file_blob = fs::read(root.join("file-blob")).unwrap();
        let mut decoded = Zeroizing::new(Vec::new());
        decode_blob_into(&file_blob, &identity(), &key(), ceiling, &mut decoded).unwrap();
        assert_eq!(decoded.as_slice(), content.as_slice());
        fs::remove_dir_all(root).unwrap();
    }

    // Scope boundary: this isolated codec has no catalogue, pending states, audit trail
    // or crash-recovery logic. Durability means file sync + directory sync + one atomic
    // create-only link (or one atomic rename for the mutable pointer); crash/restart
    // reconciliation and monotone anchoring against old vault/head rollback are
    // deliberately out of scope and remain separately required.
}

/// Portable tests for the in-memory API: no vault root, no filesystem, synthetic data only.
#[cfg(test)]
mod memory_tests {
    use super::*;

    fn identity() -> BlobIdentity<'static> {
        BlobIdentity {
            installation_id: "install-a",
            vault_id: "vault-a",
            tenant: "tenant-a",
            document_ref: "doc-a",
            version_ref: "version-a",
            key_id: "key-a",
            keyring_ref: "keyring-a",
            blob_type: BlobType::Original,
        }
    }

    fn key() -> Zeroizing<[u8; 32]> {
        Zeroizing::new([7; 32])
    }

    fn ceiling() -> usize {
        4 * CHUNK_SIZE
    }

    fn sentinel() -> Zeroizing<Vec<u8>> {
        Zeroizing::new(b"pre-existing clear output".to_vec())
    }

    #[test]
    fn portable_round_trip_keeps_exact_v1_framing() {
        for size in [
            0,
            1,
            CHUNK_SIZE - 1,
            CHUNK_SIZE,
            CHUNK_SIZE + 1,
            CHUNK_SIZE * 2 + 17,
        ] {
            let plaintext: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
            let blob = encode_blob(&plaintext, &identity(), &key(), ceiling()).unwrap();

            let mut cursor = io::Cursor::new(&blob);
            let (header, length, count) = read_header(&mut cursor, &identity()).unwrap();
            assert_eq!(length, size as u64);
            assert_eq!(count, count_for(length).unwrap());
            assert_eq!(
                blob.len(),
                header.len() + size + (count as usize) * (NONCE_SIZE + TAG_SIZE)
            );

            let mut output = Zeroizing::new(Vec::new());
            decode_blob_into(&blob, &identity(), &key(), ceiling(), &mut output).unwrap();
            assert_eq!(output.as_slice(), plaintext.as_slice());
        }
    }

    #[test]
    fn authenticated_length_checks_the_header_tag_without_decoding_the_body() {
        let plaintext = vec![0x31; CHUNK_SIZE * 2 + 5];
        let blob = encode_blob(&plaintext, &identity(), &key(), ceiling()).unwrap();
        assert_eq!(
            authenticated_blob_len(&blob, &identity(), &key(), ceiling()).unwrap(),
            plaintext.len()
        );

        let mut cursor = io::Cursor::new(&blob);
        let (header, _, _) = read_header(&mut cursor, &identity()).unwrap();
        let mut damaged = blob;
        damaged[header.len() + NONCE_SIZE] ^= 1;
        assert!(authenticated_blob_len(&damaged, &identity(), &key(), ceiling()).is_err());
    }

    #[test]
    fn corrupt_final_chunk_never_delivers_earlier_plaintext() {
        let plaintext = vec![0x3c; CHUNK_SIZE * 2 + 17]; // three chunks
        let blob = encode_blob(&plaintext, &identity(), &key(), ceiling()).unwrap();
        let mut cursor = io::Cursor::new(&blob);
        let (header, _, count) = read_header(&mut cursor, &identity()).unwrap();
        let record_len = NONCE_SIZE + CHUNK_SIZE + TAG_SIZE;
        let last_record = header.len() + (count as usize - 1) * record_len;

        let mut damaged = blob.clone();
        damaged[last_record + NONCE_SIZE + 7] ^= 1; // ciphertext, tag left intact
        let mut output = sentinel();
        assert_eq!(
            decode_blob_into(&damaged, &identity(), &key(), ceiling(), &mut output)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(output.as_slice(), b"pre-existing clear output");
    }

    #[test]
    fn ciphertext_plaintext_and_chunk_ceilings_fail_before_delivery() {
        let plaintext = vec![0x44; 2048];
        let blob = encode_blob(&plaintext, &identity(), &key(), ceiling()).unwrap();
        let mut output = sentinel();

        // Declared plaintext above the caller cap, with an otherwise valid frame.
        let error = decode_blob_into(&blob, &identity(), &key(), 1024, &mut output).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("plaintext exceeds limit"),
            "{error}"
        );
        assert_eq!(output.as_slice(), b"pre-existing clear output");

        // Snapshot above the a priori ciphertext ceiling is rejected before header parsing.
        let oversized = vec![0x55; ciphertext_ceiling(512).unwrap() + 1];
        let error =
            decode_blob_into(&oversized, &identity(), &key(), 512, &mut output).unwrap_err();
        assert!(
            error.to_string().contains("ciphertext exceeds limit"),
            "{error}"
        );
        assert_eq!(output.as_slice(), b"pre-existing clear output");

        // A count above the format's MAX_CHUNKS fails before any plaintext allocation.
        let mut forged = blob.clone();
        forged[22..30].copy_from_slice(&((1u64 << 20) + 1).to_le_bytes());
        assert_eq!(
            decode_blob_into(&forged, &identity(), &key(), ceiling(), &mut output)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(output.as_slice(), b"pre-existing clear output");

        // The encoder refuses an input over its ceiling before writing records.
        assert!(encode_blob(&plaintext, &identity(), &key(), 1024).is_err());
    }

    #[test]
    fn wrong_key_and_identity_fail_closed_without_replacing_output() {
        let blob = encode_blob(b"synthetic plaintext", &identity(), &key(), ceiling()).unwrap();
        let mut output = sentinel();
        assert!(decode_blob_into(
            &blob,
            &identity(),
            &Zeroizing::new([8; 32]),
            ceiling(),
            &mut output
        )
        .is_err());
        assert_eq!(output.as_slice(), b"pre-existing clear output");

        let mut changed = identity();
        changed.tenant = "tenant-b";
        assert!(decode_blob_into(&blob, &changed, &key(), ceiling(), &mut output).is_err());
        assert_eq!(output.as_slice(), b"pre-existing clear output");
    }
}

#[cfg(all(test, not(unix)))]
mod unsupported_tests {
    use super::*;

    #[test]
    fn fails_closed_without_durable_publication() {
        let identity = BlobIdentity {
            installation_id: "install-a",
            vault_id: "vault-a",
            tenant: "tenant-a",
            document_ref: "doc-a",
            version_ref: "version-a",
            key_id: "key-a",
            keyring_ref: "keyring-a",
            blob_type: BlobType::Original,
        };
        let vault = VaultRoot {};
        let key = Zeroizing::new([7; 32]);
        assert_eq!(
            write_blob(
                &vault,
                "blob",
                &mut io::Cursor::new(b"synthetic"),
                &identity,
                &key
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::Unsupported,
        );
        assert_eq!(
            read_blob(&vault, "blob", &mut Vec::new(), &identity, &key)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported,
        );
        assert_eq!(
            replace_blob(
                &vault,
                "blob",
                &mut io::Cursor::new(b"synthetic"),
                &identity,
                &key
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::Unsupported,
        );
    }
}
