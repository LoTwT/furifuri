//! Content-addressed temporary local blob store for pasted/dropped images and binary attachments.
//!
//! Large binary payloads stay in Rust and on disk so QuickJS state only holds compact
//! `blob_id` metadata rather than Base64-encoded images.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// Default maximum payload size accepted by [`BlobStore`] (32 MiB).
pub const DEFAULT_MAX_BLOB_BYTES: usize = 32 * 1024 * 1024;

static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

/// Metadata for a stored content-addressed blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRecord {
    pub blob_id: String,
    pub path: PathBuf,
    pub file_url: String,
    pub mime: String,
    pub byte_len: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub deduplicated: bool,
}

/// Summary returned by [`BlobStore::gc_unreferenced`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobGcReport {
    pub scanned_files: usize,
    pub kept_referenced: usize,
    pub kept_within_grace: usize,
    pub deleted_blobs: usize,
    pub deleted_temp_files: usize,
    pub freed_bytes: u64,
}

/// Errors returned by [`BlobStore`] operations.
#[derive(Debug)]
pub enum BlobStoreError {
    EmptyPayload,
    TooLarge { size: usize, limit: usize },
    InvalidBlobId(String),
    InvalidFileUri(String),
    NotAFile(PathBuf),
    NotFound(String),
    Io(io::Error),
}

impl fmt::Display for BlobStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPayload => write!(f, "blob payload must not be empty"),
            Self::TooLarge { size, limit } => {
                write!(f, "blob payload ({size} bytes) exceeds limit ({limit} bytes)")
            }
            Self::InvalidBlobId(id) => write!(f, "invalid blob_id: {id}"),
            Self::InvalidFileUri(uri) => write!(f, "invalid file URI: {uri}"),
            Self::NotAFile(path) => write!(f, "path is not a regular file: {}", path.display()),
            Self::NotFound(id) => write!(f, "blob not found: {id}"),
            Self::Io(err) => write!(f, "blob store I/O error: {err}"),
        }
    }
}

impl std::error::Error for BlobStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for BlobStoreError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// Lightweight local content-addressed binary store backed by temporary disk files.
pub struct BlobStore {
    root_dir: PathBuf,
    max_bytes: usize,
    index: Mutex<HashMap<String, BlobRecord>>,
}

impl BlobStore {
    /// Creates a store rooted at `root_dir` with a per-blob size ceiling.
    pub fn new(root_dir: PathBuf, max_bytes: usize) -> Self {
        Self {
            root_dir,
            max_bytes: max_bytes.max(1),
            index: Mutex::new(HashMap::new()),
        }
    }

    /// Opens a persistent content-addressed blob store at `root_dir`, creating the directory
    /// if needed. Existing `<blob_id>.*` files on disk are lazily indexed on demand by [`Self::get`]
    /// and [`Self::read_bytes`] across cold starts.
    pub fn open(root_dir: PathBuf) -> Result<Self, BlobStoreError> {
        Self::open_with_limit(root_dir, DEFAULT_MAX_BLOB_BYTES)
    }

    /// Opens a persistent content-addressed blob store with an explicit payload size ceiling.
    pub fn open_with_limit(root_dir: PathBuf, max_bytes: usize) -> Result<Self, BlobStoreError> {
        fs::create_dir_all(&root_dir)?;
        Ok(Self::new(root_dir, max_bytes))
    }

    /// Creates a store under the OS temporary directory scoped to `furifuri-blobs`.
    pub fn default_temp() -> Self {
        let dir = std::env::temp_dir().join("furifuri-blobs");
        Self::new(dir, DEFAULT_MAX_BLOB_BYTES)
    }

    /// Returns the root directory where blobs are persisted.
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Returns the configured maximum blob payload size in bytes.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Decodes a `file://` URI, validates it is a regular file within `max_bytes`,
    /// and stores its bytes in this content-addressed store.
    pub fn put_from_file_uri(
        &self,
        uri: &str,
        mime_hint: Option<&str>,
    ) -> Result<(PathBuf, BlobRecord), BlobStoreError> {
        let path = decode_file_uri(uri)?;
        let record = self.put_from_path(&path, mime_hint)?;
        Ok((path, record))
    }

    /// Validates that `path` is a regular file within `max_bytes` and stores its bytes.
    pub fn put_from_path(
        &self,
        path: &Path,
        mime_hint: Option<&str>,
    ) -> Result<BlobRecord, BlobStoreError> {
        let meta = fs::metadata(path)?;
        if !meta.is_file() {
            return Err(BlobStoreError::NotAFile(path.to_path_buf()));
        }
        let len = meta.len();
        if len == 0 {
            return Err(BlobStoreError::EmptyPayload);
        }
        if len > self.max_bytes as u64 {
            return Err(BlobStoreError::TooLarge {
                size: usize::try_from(len).unwrap_or(usize::MAX),
                limit: self.max_bytes,
            });
        }
        let bytes = fs::read(path)?;
        let mime = resolve_file_mime(path, mime_hint);
        self.put(&bytes, &mime)
    }

    /// Stores `bytes` under its SHA-256 content digest and returns its metadata record.
    pub fn put(&self, bytes: &[u8], mime: &str) -> Result<BlobRecord, BlobStoreError> {
        if bytes.is_empty() {
            return Err(BlobStoreError::EmptyPayload);
        }
        if bytes.len() > self.max_bytes {
            return Err(BlobStoreError::TooLarge {
                size: bytes.len(),
                limit: self.max_bytes,
            });
        }

        let normalized_mime = normalize_mime(mime);
        let ext = extension_for_mime(&normalized_mime);
        let blob_id = sha256_hex(bytes);
        let (width, height) = probe_image_dimensions(bytes);

        fs::create_dir_all(&self.root_dir)?;
        let final_path = self.root_dir.join(format!("{blob_id}.{ext}"));

        let deduplicated = if final_path.exists() {
            true
        } else {
            let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
            let tmp_path = self
                .root_dir
                .join(format!(".{blob_id}.{}.{nonce}.tmp", std::process::id()));
            fs::write(&tmp_path, bytes)?;
            match fs::rename(&tmp_path, &final_path) {
                Ok(()) => false,
                Err(err) => {
                    let _ = fs::remove_file(&tmp_path);
                    if final_path.exists() {
                        true
                    } else {
                        return Err(BlobStoreError::Io(err));
                    }
                }
            }
        };

        let record = BlobRecord {
            blob_id: blob_id.clone(),
            file_url: path_to_file_url(&final_path),
            path: final_path,
            mime: normalized_mime,
            byte_len: bytes.len() as u64,
            width,
            height,
            deduplicated,
        };

        let mut index = self
            .index
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        index.insert(blob_id, record.clone());
        Ok(record)
    }

    /// Looks up metadata for `blob_id`, verifying the backing file still exists.
    ///
    /// On an in-memory cache miss (for example after an application cold start), scans
    /// `root_dir` for `<blob_id>.*`, reconstructs MIME type, byte length, and PNG/JPEG/WebP/GIF
    /// dimensions from disk, and backfills the in-memory index.
    pub fn get(&self, blob_id: &str) -> Option<BlobRecord> {
        if !is_valid_blob_id(blob_id) {
            return None;
        }
        {
            let mut index = self
                .index
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(record) = index.get(blob_id).cloned() {
                if record.path.exists() {
                    return Some(record);
                }
                index.remove(blob_id);
            }
        }

        // Cold-start fallback: scan root_dir for `<blob_id>.*` and reconstruct metadata.
        let path = self.find_blob_path_on_disk(blob_id)?;
        let record = reconstruct_blob_record(blob_id, path)?;
        let mut index = self
            .index
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        index.insert(blob_id.to_owned(), record.clone());
        Some(record)
    }

    /// Reads the raw bytes of a previously stored blob (including blobs persisted prior to restart).
    pub fn read_bytes(&self, blob_id: &str) -> Result<Vec<u8>, BlobStoreError> {
        if !is_valid_blob_id(blob_id) {
            return Err(BlobStoreError::InvalidBlobId(blob_id.to_owned()));
        }
        let record = self
            .get(blob_id)
            .ok_or_else(|| BlobStoreError::NotFound(blob_id.to_owned()))?;
        Ok(fs::read(&record.path)?)
    }

    /// Removes a blob from disk and the in-memory index (works across cold starts too).
    pub fn remove(&self, blob_id: &str) -> Result<bool, BlobStoreError> {
        if !is_valid_blob_id(blob_id) {
            return Err(BlobStoreError::InvalidBlobId(blob_id.to_owned()));
        }
        let removed_path = {
            let mut index = self
                .index
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            index.remove(blob_id).map(|record| record.path)
        }
        .or_else(|| self.find_blob_path_on_disk(blob_id));

        let Some(path) = removed_path else {
            return Ok(false);
        };
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(BlobStoreError::Io(err)),
        }
    }

    /// Reclaims unreferenced blob files (and expired `.tmp` staging files) older than
    /// `staging_grace` relative to `now`, preserving every `blob_id` in `referenced_ids`
    /// and any recently staged draft files within the grace window.
    pub fn gc_unreferenced(
        &self,
        referenced_ids: &HashSet<String>,
        staging_grace: Duration,
        now: SystemTime,
    ) -> Result<BlobGcReport, BlobStoreError> {
        let mut report = BlobGcReport::default();
        if !self.root_dir.exists() {
            return Ok(report);
        }

        let mut deleted_ids = Vec::new();
        for entry in fs::read_dir(&self.root_dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(BlobStoreError::Io(err)),
            };
            if !meta.is_file() {
                continue;
            }
            report.scanned_files += 1;

            let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let modified = meta.modified().unwrap_or(now);
            let age = now.duration_since(modified).unwrap_or(Duration::ZERO);

            if file_name.starts_with('.') && file_name.ends_with(".tmp") {
                if age < staging_grace {
                    report.kept_within_grace += 1;
                } else {
                    match fs::remove_file(&path) {
                        Ok(()) => {
                            report.deleted_temp_files += 1;
                            report.freed_bytes += meta.len();
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => return Err(BlobStoreError::Io(err)),
                    }
                }
                continue;
            }

            let Some((stem, _ext)) = file_name.split_once('.') else {
                continue;
            };
            if !is_valid_blob_id(stem) {
                continue;
            }

            if referenced_ids.contains(stem) {
                report.kept_referenced += 1;
                continue;
            }

            if age < staging_grace {
                report.kept_within_grace += 1;
                continue;
            }

            match fs::remove_file(&path) {
                Ok(()) => {
                    report.deleted_blobs += 1;
                    report.freed_bytes += meta.len();
                    deleted_ids.push(stem.to_owned());
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(BlobStoreError::Io(err)),
            }
        }

        if !deleted_ids.is_empty() {
            let mut index = self
                .index
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for id in deleted_ids {
                index.remove(&id);
            }
        }

        Ok(report)
    }

    fn find_blob_path_on_disk(&self, blob_id: &str) -> Option<PathBuf> {
        let prefix = format!("{blob_id}.");
        let entries = fs::read_dir(&self.root_dir).ok()?;
        let mut matches: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                let name = path.file_name()?.to_str()?;
                if name.starts_with(&prefix) && entry.metadata().ok()?.is_file() {
                    Some(path)
                } else {
                    None
                }
            })
            .collect();
        matches.sort();
        matches.into_iter().next()
    }

    /// Deletes all tracked blobs owned by this store instance.
    pub fn cleanup_all(&self) -> Result<usize, BlobStoreError> {
        let records: Vec<BlobRecord> = {
            let mut index = self
                .index
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            index.drain().map(|(_, v)| v).collect()
        };
        let mut deleted = 0;
        for record in records {
            match fs::remove_file(&record.path) {
                Ok(()) => deleted += 1,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(BlobStoreError::Io(err)),
            }
        }
        Ok(deleted)
    }
}

fn is_valid_blob_id(blob_id: &str) -> bool {
    blob_id.len() == 64 && blob_id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn reconstruct_blob_record(blob_id: &str, path: PathBuf) -> Option<BlobRecord> {
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let byte_len = meta.len();
    let mime = infer_mime_from_path(&path).to_owned();
    let (width, height) = if mime.starts_with("image/") {
        fs::read(&path)
            .map(|bytes| probe_image_dimensions(&bytes))
            .unwrap_or((None, None))
    } else {
        (None, None)
    };
    Some(BlobRecord {
        blob_id: blob_id.to_owned(),
        file_url: path_to_file_url(&path),
        path,
        mime,
        byte_len,
        width,
        height,
        deduplicated: true,
    })
}

fn normalize_mime(mime: &str) -> String {
    let base = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if base.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        base
    }
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/svg+xml" => "svg",
        "image/tiff" => "tiff",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        _ => "bin",
    }
}

/// Infers a MIME type from a file extension when the platform did not supply a specific type.
pub fn infer_mime_from_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("svg") => "image/svg+xml",
        Some("tif" | "tiff") => "image/tiff",
        Some("pdf") => "application/pdf",
        Some("txt" | "md" | "markdown") => "text/plain",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

fn resolve_file_mime(path: &Path, mime_hint: Option<&str>) -> String {
    if let Some(hint) = mime_hint {
        let normalized = normalize_mime(hint);
        if !normalized.is_empty()
            && normalized != "application/octet-stream"
            && !normalized.ends_with("/*")
        {
            return normalized;
        }
    }
    infer_mime_from_path(path).to_owned()
}

fn percent_decode_utf8(input: &str, original_uri: &str) -> Result<String, BlobStoreError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(BlobStoreError::InvalidFileUri(original_uri.to_owned()));
            }
            let hi = hex_nibble(bytes[i + 1])
                .ok_or_else(|| BlobStoreError::InvalidFileUri(original_uri.to_owned()))?;
            let lo = hex_nibble(bytes[i + 2])
                .ok_or_else(|| BlobStoreError::InvalidFileUri(original_uri.to_owned()))?;
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return Err(BlobStoreError::InvalidFileUri(original_uri.to_owned()));
            }
            out.push(decoded);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return Err(BlobStoreError::InvalidFileUri(original_uri.to_owned()));
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| BlobStoreError::InvalidFileUri(original_uri.to_owned()))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decodes a `file://` URI into a local filesystem path string for either Windows or POSIX rules.
///
/// Supports:
/// - UTF-8 percent decoding (e.g. `%20`, `%E4%B8%AD%E6%96%87`)
/// - `file:///path` and `file://localhost/path`
/// - Windows drive paths (`file:///C:/Users/Alice%20Smith/a.png` -> `C:\Users\Alice Smith\a.png`)
/// - Windows UNC paths (`file://server/share/dir/a.png` -> `\\server\share\dir\a.png`)
pub fn decode_file_uri_for_target(uri: &str, is_windows: bool) -> Result<String, BlobStoreError> {
    let trimmed = uri.trim();
    if !trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"file://"))
    {
        return Err(BlobStoreError::InvalidFileUri(uri.to_owned()));
    }
    let rest = &trimmed[7..];
    // Strip optional query/fragment if a caller passed one.
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);

    let (authority, raw_path) = if rest.starts_with('/') {
        ("", rest)
    } else if let Some(slash_idx) = rest.find('/') {
        (&rest[..slash_idx], &rest[slash_idx..])
    } else {
        return Err(BlobStoreError::InvalidFileUri(uri.to_owned()));
    };

    let decoded_path = percent_decode_utf8(raw_path, uri)?;

    if is_windows {
        if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
            let decoded_host = percent_decode_utf8(authority, uri)?;
            if decoded_host.is_empty() || decoded_host.contains(['/', '\\', ':']) {
                return Err(BlobStoreError::InvalidFileUri(uri.to_owned()));
            }
            let win_rest = decoded_path.replace('/', "\\");
            return Ok(format!("\\\\{decoded_host}{win_rest}"));
        }

        // Expect `/C:/...` (or `/C:` / `/C|/...`).
        let bytes = decoded_path.as_bytes();
        if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && matches!(bytes[2], b':' | b'|') {
            let mut normalized = String::with_capacity(decoded_path.len() - 1);
            normalized.push(bytes[1] as char);
            normalized.push(':');
            normalized.push_str(&decoded_path[3..].replace('/', "\\"));
            return Ok(normalized);
        }
        return Err(BlobStoreError::InvalidFileUri(uri.to_owned()));
    }

    // POSIX: only empty authority or `localhost` is a local file path.
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return Err(BlobStoreError::InvalidFileUri(uri.to_owned()));
    }
    if !decoded_path.starts_with('/') {
        return Err(BlobStoreError::InvalidFileUri(uri.to_owned()));
    }
    Ok(decoded_path)
}

/// Decodes a `file://` URI into a native [`PathBuf`] for the current host OS.
pub fn decode_file_uri(uri: &str) -> Result<PathBuf, BlobStoreError> {
    decode_file_uri_for_target(uri, cfg!(target_os = "windows")).map(PathBuf::from)
}

fn percent_encode_file_path(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        let is_safe = matches!(
            b,
            b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b'-'
                | b'.'
                | b'_'
                | b'~'
                | b'/'
                | b':'
        );
        if is_safe {
            encoded.push(b as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(b >> 4) as usize] as char);
            encoded.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    encoded
}

fn path_to_file_url(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let encoded = percent_encode_file_path(&raw);
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

/// Best-effort header inspection for common image formats (PNG, GIF, JPEG, WebP).
pub fn probe_image_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    // PNG: 8-byte signature + length(4) + "IHDR"(4) + width(4) + height(4)
    if bytes.len() >= 24 && bytes[0..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a] {
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return (Some(width), Some(height));
    }

    // GIF87a / GIF89a: 6-byte signature + width(u16 LE) + height(u16 LE)
    if bytes.len() >= 10 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        return (Some(width), Some(height));
    }

    // WebP: RIFF....WEBP
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        if &bytes[12..16] == b"VP8X" {
            let width = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
            let height = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
            return (Some(width), Some(height));
        }
        if &bytes[12..16] == b"VP8 " && bytes[23..26] == [0x9d, 0x01, 0x2a] {
            let width = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff) as u32;
            let height = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff) as u32;
            return (Some(width), Some(height));
        }
        if &bytes[12..16] == b"VP8L" && bytes.len() >= 25 && bytes[20] == 0x2f {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let width = (bits & 0x3fff) + 1;
            let height = ((bits >> 14) & 0x3fff) + 1;
            return (Some(width), Some(height));
        }
    }

    // JPEG: scan SOF0..SOF3 markers
    if bytes.len() >= 4 && bytes[0] == 0xff && bytes[1] == 0xd8 {
        let mut i = 2;
        while i + 9 < bytes.len() {
            if bytes[i] != 0xff {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i] == 0xff {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            if marker == 0xd9 || marker == 0xda {
                break;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            if matches!(marker, 0xc0..=0xc3) && seg_len >= 7 {
                let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
                let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                return (Some(width), Some(height));
            }
            i += seg_len;
        }
    }

    (None, None)
}

/// Pure-Rust FIPS 180-4 SHA-256 hex digest (zero external crate dependencies).
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_dir(name: &str) -> PathBuf {
        let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "furifuri-core-blob-test-{}-{}-{nonce}",
            name,
            std::process::id()
        ))
    }

    fn minimal_png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes
    }

    #[test]
    fn sha256_matches_nist_test_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn puts_deduplicates_reads_and_removes_blobs() {
        let dir = unique_test_dir("roundtrip");
        let store = BlobStore::new(dir.clone(), 1024 * 1024);
        let payload = minimal_png(640, 360);

        let first = store.put(&payload, "image/png; charset=binary").unwrap();
        assert!(!first.deduplicated);
        assert_eq!(first.mime, "image/png");
        assert_eq!(first.byte_len, payload.len() as u64);
        assert_eq!(first.width, Some(640));
        assert_eq!(first.height, Some(360));
        assert!(first.path.exists());
        assert!(first.path.to_string_lossy().ends_with(".png"));
        assert!(first.file_url.starts_with("file:///"));

        let second = store.put(&payload, "image/png").unwrap();
        assert!(second.deduplicated);
        assert_eq!(second.blob_id, first.blob_id);
        assert_eq!(second.path, first.path);

        assert_eq!(store.read_bytes(&first.blob_id).unwrap(), payload);
        assert_eq!(store.get(&first.blob_id).unwrap().blob_id, first.blob_id);

        assert!(store.remove(&first.blob_id).unwrap());
        assert!(!first.path.exists());
        assert!(store.get(&first.blob_id).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_empty_oversize_and_traversal_blob_ids() {
        let dir = unique_test_dir("limits");
        let store = BlobStore::new(dir.clone(), 16);

        assert!(matches!(
            store.put(&[], "image/png"),
            Err(BlobStoreError::EmptyPayload)
        ));
        assert!(matches!(
            store.put(&[1u8; 32], "image/png"),
            Err(BlobStoreError::TooLarge {
                size: 32,
                limit: 16
            })
        ));
        assert!(matches!(
            store.read_bytes("../etc/passwd"),
            Err(BlobStoreError::InvalidBlobId(_))
        ));
        assert!(matches!(
            store.remove("../etc/passwd"),
            Err(BlobStoreError::InvalidBlobId(_))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn decodes_posix_windows_drive_unc_and_utf8_file_uris() {
        assert_eq!(
            decode_file_uri_for_target("file:///tmp/Alice%20Smith/%E6%B5%8B%E8%AF%95.png", false)
                .unwrap(),
            "/tmp/Alice Smith/测试.png"
        );
        assert_eq!(
            decode_file_uri_for_target("file://localhost/Users/a/shot.png", false).unwrap(),
            "/Users/a/shot.png"
        );
        assert!(decode_file_uri_for_target("file://remote-host/tmp/a.png", false).is_err());

        assert_eq!(
            decode_file_uri_for_target(
                "file:///C:/Users/Alice%20Smith/%E6%88%AA%E5%9B%BE.png",
                true
            )
            .unwrap(),
            r"C:\Users\Alice Smith\截图.png"
        );
        assert_eq!(
            decode_file_uri_for_target("file://localhost/D:/work/spec.pdf", true).unwrap(),
            r"D:\work\spec.pdf"
        );
        assert_eq!(
            decode_file_uri_for_target("file://fileserver/share/My%20Docs/a.png", true).unwrap(),
            r"\\fileserver\share\My Docs\a.png"
        );
        assert!(decode_file_uri_for_target("file:///tmp/no-drive.png", true).is_err());
        assert!(decode_file_uri_for_target("https://example.com/a.png", false).is_err());
        assert!(decode_file_uri_for_target("file:///tmp/%ZZ.png", false).is_err());
    }

    #[test]
    fn ingests_local_file_uri_and_enforces_regular_file_and_size_limit() {
        let dir = unique_test_dir("file-uri");
        let src_dir = dir.join("drop source");
        fs::create_dir_all(&src_dir).unwrap();

        let png_path = src_dir.join("测试 photo.png");
        let png_bytes = minimal_png(128, 64);
        fs::write(&png_path, &png_bytes).unwrap();

        let store = BlobStore::new(dir.join("store"), 64);
        let raw_url = path_to_file_url(&png_path)
            .replace(' ', "%20")
            .replace("测试", "%E6%B5%8B%E8%AF%95");
        let (decoded, record) = store.put_from_file_uri(&raw_url, None).unwrap();
        assert_eq!(decoded, png_path);
        assert_eq!(record.mime, "image/png");
        assert_eq!(record.width, Some(128));
        assert_eq!(record.height, Some(64));
        assert_eq!(record.byte_len, png_bytes.len() as u64);
        assert_eq!(store.read_bytes(&record.blob_id).unwrap(), png_bytes);

        // Directory URI must be rejected as NotAFile.
        let dir_url = path_to_file_url(&src_dir).replace(' ', "%20");
        assert!(matches!(
            store.put_from_file_uri(&dir_url, None),
            Err(BlobStoreError::NotAFile(_))
        ));

        // Oversized file must be rejected as TooLarge without reading into BlobStore.
        let big_path = src_dir.join("too-big.bin");
        fs::write(&big_path, vec![7u8; 128]).unwrap();
        let big_url = path_to_file_url(&big_path).replace(' ', "%20");
        assert!(matches!(
            store.put_from_file_uri(&big_url, None),
            Err(BlobStoreError::TooLarge {
                size: 128,
                limit: 64
            })
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_non_ascii_malformed_uris_and_colon_in_windows_unc_host() {
        // Multi-byte UTF-8 where byte index 7 falls inside a multibyte character must not panic.
        for malformed in ["你好啊", "测试file://a", "file:/中文路径", "日本語テスト"] {
            assert!(matches!(
                decode_file_uri_for_target(malformed, false),
                Err(BlobStoreError::InvalidFileUri(_))
            ));
            assert!(matches!(
                decode_file_uri_for_target(malformed, true),
                Err(BlobStoreError::InvalidFileUri(_))
            ));
        }

        // Windows UNC branch must reject hosts containing ':' (e.g. missing 3rd slash before drive).
        for bad_unc in [
            "file://C:/Users/Alice/a.png",
            "file://fileserver:445/share/a.png",
            "file://fileserver%3A445/share/a.png",
        ] {
            assert!(
                matches!(
                    decode_file_uri_for_target(bad_unc, true),
                    Err(BlobStoreError::InvalidFileUri(_))
                ),
                "expected InvalidFileUri for `{bad_unc}`"
            );
        }
    }

    #[test]
    fn path_to_file_url_percent_encodes_special_chars_and_roundtrips() {
        let posix_path = Path::new("/tmp/My Folder/100% #1?draft 测试.png");
        let posix_url = path_to_file_url(posix_path);
        assert_eq!(
            posix_url,
            "file:///tmp/My%20Folder/100%25%20%231%3Fdraft%20%E6%B5%8B%E8%AF%95.png"
        );
        assert_eq!(
            decode_file_uri_for_target(&posix_url, false).unwrap(),
            "/tmp/My Folder/100% #1?draft 测试.png"
        );

        let win_url = path_to_file_url(Path::new(r"C:\Users\Alice Smith\50% #tag.png"));
        assert_eq!(
            win_url,
            "file:///C:/Users/Alice%20Smith/50%25%20%23tag.png"
        );
        assert_eq!(
            decode_file_uri_for_target(&win_url, true).unwrap(),
            r"C:\Users\Alice Smith\50% #tag.png"
        );
    }

    fn minimal_jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xc0];
        bytes.extend_from_slice(&11u16.to_be_bytes());
        bytes.push(8); // precision
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[3, 1, 0x11, 0]);
        bytes.extend_from_slice(&[0xff, 0xd9]);
        bytes
    }

    fn minimal_gif(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 0]);
        bytes
    }

    fn minimal_webp_vp8x(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(30);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&22u32.to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(b"VP8X");
        bytes.extend_from_slice(&10u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 4]);
        let w = (width - 1).to_le_bytes();
        let h = (height - 1).to_le_bytes();
        bytes.extend_from_slice(&w[..3]);
        bytes.extend_from_slice(&h[..3]);
        bytes
    }

    #[test]
    fn cold_start_reopen_reconstructs_metadata_and_reads_bytes() {
        let dir = unique_test_dir("cold-start");
        let writer = BlobStore::open(dir.clone()).unwrap();

        let png = minimal_png(800, 600);
        let jpg = minimal_jpeg(320, 240);
        let gif = minimal_gif(64, 48);
        let webp = minimal_webp_vp8x(1024, 512);

        let r_png = writer.put(&png, "image/png").unwrap();
        let r_jpg = writer.put(&jpg, "image/jpeg").unwrap();
        let r_gif = writer.put(&gif, "image/gif").unwrap();
        let r_webp = writer.put(&webp, "image/webp").unwrap();
        drop(writer);

        // Fresh store instance with empty in-memory index simulates cold start after restart.
        let reader = BlobStore::open(dir.clone()).unwrap();

        let got_png = reader.get(&r_png.blob_id).expect("png must survive restart");
        assert_eq!(got_png.mime, "image/png");
        assert_eq!(got_png.byte_len, png.len() as u64);
        assert_eq!((got_png.width, got_png.height), (Some(800), Some(600)));
        assert_eq!(reader.read_bytes(&r_png.blob_id).unwrap(), png);

        let got_jpg = reader.get(&r_jpg.blob_id).expect("jpg must survive restart");
        assert_eq!(got_jpg.mime, "image/jpeg");
        assert_eq!((got_jpg.width, got_jpg.height), (Some(320), Some(240)));

        let got_gif = reader.get(&r_gif.blob_id).expect("gif must survive restart");
        assert_eq!(got_gif.mime, "image/gif");
        assert_eq!((got_gif.width, got_gif.height), (Some(64), Some(48)));

        let got_webp = reader.get(&r_webp.blob_id).expect("webp must survive restart");
        assert_eq!(got_webp.mime, "image/webp");
        assert_eq!((got_webp.width, got_webp.height), (Some(1024), Some(512)));

        // Remove after cold start also removes from disk cleanly.
        assert!(reader.remove(&r_gif.blob_id).unwrap());
        assert!(reader.get(&r_gif.blob_id).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_unreferenced_preserves_referenced_and_grace_files_and_deletes_expired() {
        let dir = unique_test_dir("gc");
        let store = BlobStore::open(dir.clone()).unwrap();

        let kept = store.put(&minimal_png(16, 16), "image/png").unwrap();
        let unref = store.put(&minimal_png(32, 32), "image/png").unwrap();
        let stale_tmp = dir.join(".orphan.123.1.tmp");
        fs::write(&stale_tmp, b"partial-write").unwrap();

        let mut referenced = HashSet::new();
        referenced.insert(kept.blob_id.clone());

        // Within staging grace window (now = current time, grace = 1 hour): nothing deleted.
        let now_recent = SystemTime::now();
        let report_grace = store
            .gc_unreferenced(&referenced, Duration::from_secs(3600), now_recent)
            .unwrap();
        assert_eq!(report_grace.kept_referenced, 1);
        assert_eq!(report_grace.kept_within_grace, 2);
        assert_eq!(report_grace.deleted_blobs, 0);
        assert_eq!(report_grace.deleted_temp_files, 0);
        assert!(unref.path.exists());
        assert!(stale_tmp.exists());

        // Past staging grace window (advance simulated `now` by 2 hours): unreferenced & stale tmp deleted.
        let now_future = now_recent + Duration::from_secs(7200);
        let report_expired = store
            .gc_unreferenced(&referenced, Duration::from_secs(3600), now_future)
            .unwrap();
        assert_eq!(report_expired.kept_referenced, 1);
        assert_eq!(report_expired.kept_within_grace, 0);
        assert_eq!(report_expired.deleted_blobs, 1);
        assert_eq!(report_expired.deleted_temp_files, 1);
        assert_eq!(
            report_expired.freed_bytes,
            unref.byte_len + "partial-write".len() as u64
        );
        assert!(kept.path.exists());
        assert!(!unref.path.exists());
        assert!(!stale_tmp.exists());
        assert!(store.get(&kept.blob_id).is_some());
        assert!(store.get(&unref.blob_id).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
