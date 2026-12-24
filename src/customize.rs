//! Low-level customization traits.
//!
//! MDT is a "Swiss army knife": every stage of a download/install can be swapped for your own
//! implementation by implementing one of these traits and handing it to [`MdtClientBuilder`] (or,
//! for the lower-level pieces, passing it directly to the relevant function).

use std::future::Future;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

#[cfg(feature = "tokio")]
use futures::StreamExt;
#[cfg(feature = "tokio")]
use tokio::io::AsyncWriteExt;

#[cfg(any(feature = "tokio", feature = "blocking"))]
use crate::error::io_error;
use crate::error::MdtError;
use crate::security::is_sha1_hex;

/// Upper bound on metadata payloads read into memory by [`Downloader::fetch`] (16 MiB).
#[cfg(any(feature = "tokio", feature = "blocking"))]
pub(crate) const MAX_METADATA_BYTES: usize = 16 * 1024 * 1024;

// ===== progress reporting =====

/// Reports status and download progress to the user.
///
/// A [`ProgressReporter`] receives coarse-grained events; how they are rendered is entirely up to
/// the implementation (a logger, a TUI progress bar, a silent sink, ...). The default
/// [`StderrReporter`] reproduces MDT's Cargo-style stderr output, keeping the `Downloading x/y`
/// line pinned to the bottom of a terminal.
pub trait ProgressReporter: Send + Sync {
    /// A one-off status line, e.g. `Downloaded client.jar by Minecraft 1.20.1`.
    fn status(&self, line: &str);
    /// A batch download-progress update (`done` of `total` files finished).
    fn progress(&self, done: usize, total: usize);
    /// The current batch is finished; flush any pinned progress line.
    fn finish(&self);
    /// A diagnostic line about MDT's internals (resolved URL, chosen fallback, skipped file, ...).
    ///
    /// Has an empty default so existing implementations keep compiling unchanged: a download never
    /// fails because a reporter cannot render a trace line. Override it to surface MDT's debug
    /// output in your own log; leave it out to keep the sink silent. Credentials embedded in URLs
    /// are redacted by the caller (see [`redact_credentials`]).
    fn debug(&self, _line: &str) {}
    /// A byte-aware progress update: `done` of `total` files, with the bytes still outstanding.
    ///
    /// Has an empty default so existing implementations keep compiling unchanged.
    fn progress_bytes(&self, _done: usize, _total: usize, _remaining_bytes: u64) {}
    /// A batch summary, emitted once when the whole download finishes.
    ///
    /// Has an empty default so existing implementations keep compiling unchanged.
    fn summary(
        &self,
        _downloaded_count: usize,
        _total_bytes: u64,
        _elapsed: Duration,
        _largest: Option<(&str, u64)>,
    ) {
    }
}

/// Emit one diagnostic line through `reporter`, redacting any credential embedded in it.
///
/// This is the single chokepoint every former `eprintln!` in the crate now goes through: no call
/// site formats a debug line on its own, so the redaction cannot be forgotten.
pub(crate) fn debug_line(reporter: &dyn ProgressReporter, line: &str) {
    reporter.debug(&redact_credentials(line));
}

/// A [`ProgressReporter`] that discards every event.
///
/// Used where MDT drives a pipeline that has no user-facing sink of its own (the low-level free
/// functions in [`crate::installer`], [`crate::virtual_dir::mount_all`]) and in tests. Pass it as
/// the `reporter` when you want a call to stay completely silent.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopReporter;

impl ProgressReporter for NoopReporter {
    fn status(&self, _line: &str) {}
    fn progress(&self, _done: usize, _total: usize) {}
    fn finish(&self) {}
}

/// Format a byte count as a human-readable size, e.g. `102.5 MiB`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit - 1])
}

/// Format a duration compactly, e.g. `1m23s` or `1h2m3s`.
pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m{}s", secs / 3600, (secs % 3600) / 60, secs % 60)
    }
}

/// Re-exported from the `security` module so `mdt::customize::redact_credentials` keeps resolving.
pub use crate::security::redact_credentials;

/// The default [`ProgressReporter`]: Cargo-style output on stderr.
///
/// On a terminal the `Downloading x/y Component(s) ...` line is rewritten in place with `\r` and
/// `status` lines are printed above it; when stderr is redirected, every event is a plain line.
pub struct StderrReporter {
    inner: Mutex<StderrState>,
}

#[derive(Default)]
struct StderrState {
    interactive: bool,
    line: Option<String>,
}

impl StderrReporter {
    /// Create a reporter that writes to stderr.
    #[must_use]
    pub fn new() -> Self {
        StderrReporter {
            inner: Mutex::new(StderrState {
                interactive: std::io::stderr().is_terminal(),
                line: None,
            }),
        }
    }
}

impl Default for StderrReporter {
    fn default() -> Self {
        Self::new()
    }
}

impl ProgressReporter for StderrReporter {
    fn status(&self, line: &str) {
        let state = self.inner.lock().unwrap();
        if state.interactive {
            if let Some(current) = &state.line {
                let width = current.chars().count();
                eprint!("\r{}\r", " ".repeat(width));
            }
            eprintln!("{line}");
            if let Some(current) = &state.line {
                eprint!("{current}");
            }
        } else {
            eprintln!("{line}");
        }
    }

    fn progress(&self, done: usize, total: usize) {
        let mut state = self.inner.lock().unwrap();
        let line = format!("Downloading {done}/{total} Component(s) ...");
        if state.interactive {
            eprint!("\r{line}");
        } else {
            eprintln!("{line}");
        }
        state.line = Some(line);
    }

    fn finish(&self) {
        let state = self.inner.lock().unwrap();
        if state.interactive {
            eprintln!();
        }
    }

    /// Print a `[mdt]`-prefixed diagnostic line above the pinned progress line.
    fn debug(&self, line: &str) {
        let state = self.inner.lock().unwrap();
        if state.interactive {
            if let Some(current) = &state.line {
                let width = current.chars().count();
                eprint!("\r{}\r", " ".repeat(width));
            }
            eprintln!("[mdt] {line}");
            if let Some(current) = &state.line {
                eprint!("{current}");
            }
        } else {
            eprintln!("[mdt] {line}");
        }
    }

    fn progress_bytes(&self, done: usize, total: usize, remaining_bytes: u64) {
        let mut state = self.inner.lock().unwrap();
        let line = format!(
            "Downloading {done}/{total} component(s), remaining bytes: {}",
            format_bytes(remaining_bytes)
        );
        if state.interactive {
            eprint!("\r{line}");
        } else {
            eprintln!("{line}");
        }
        state.line = Some(line);
    }

    fn summary(
        &self,
        downloaded_count: usize,
        total_bytes: u64,
        elapsed: Duration,
        largest: Option<(&str, u64)>,
    ) {
        let line = match largest {
            Some((name, size)) => format!(
                "Downloaded {downloaded_count} component(s) ({}) in {} (largest was `{name}` at {})",
                format_bytes(total_bytes),
                format_duration(elapsed),
                format_bytes(size)
            ),
            None => format!(
                "Downloaded {downloaded_count} component(s) ({}) in {}",
                format_bytes(total_bytes),
                format_duration(elapsed)
            ),
        };
        let mut state = self.inner.lock().unwrap();
        if state.interactive {
            if let Some(current) = &state.line {
                let width = current.chars().count();
                eprint!("\r{}\r", " ".repeat(width));
            }
        }
        eprintln!("{line}");
        state.line = None;
    }
}

// ===== transport =====

/// The raw transport: fetches URLs.
///
/// `download` streams a URL into a local file (the bulk path — assets, libraries, JARs), and
/// `fetch` reads a URL into a string (metadata — manifests, loader profiles, checksums). Neither
/// performs checksum verification; the caller decides when to verify. A non-2xx response must be
/// surfaced as [`MdtError::NetworkError`].
pub trait Downloader: Send + Sync {
    /// Stream `url` into `dest`, creating parent directories as needed.
    fn download<'a>(
        &'a self,
        url: &'a str,
        dest: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<(), MdtError>> + Send + 'a>>;

    /// Read `url` into a UTF-8 string (small metadata payloads).
    fn fetch<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, MdtError>> + Send + 'a>>;

    /// Stream `url` into `dest`, aborting if the body would exceed `max_bytes` (when set).
    ///
    /// The built-in transports enforce the limit while streaming, so an oversized response is
    /// rejected before it can exhaust disk space. The default implementation delegates to
    /// [`Downloader::download`] for custom transports.
    fn download_bounded<'a>(
        &'a self,
        url: &'a str,
        dest: &'a Path,
        _max_bytes: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), MdtError>> + Send + 'a>> {
        self.download(url, dest)
    }
}

/// The default [`Downloader`], backed by a [`reqwest::Client`].
#[cfg(feature = "tokio")]
pub struct HttpDownloader {
    client: reqwest::Client,
}

#[cfg(feature = "tokio")]
impl HttpDownloader {
    /// Build a downloader over an existing client.
    #[must_use]
    pub fn new(client: reqwest::Client) -> Self {
        HttpDownloader { client }
    }
}

/// Open `dest` for a download, refusing to write through a symlink and creating exclusively.
#[cfg(feature = "tokio")]
async fn create_download_file(dest: &Path) -> Result<tokio::fs::File, MdtError> {
    match tokio::fs::symlink_metadata(dest).await {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(MdtError::UnsafeArchivePath {
                entry: dest.display().to_string(),
                reason: "download destination is a symbolic link",
            });
        }
        Ok(meta) if meta.is_dir() => {
            return Err(MdtError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("download destination is a directory: {}", dest.display()),
            )));
        }
        Ok(_) => tokio::fs::remove_file(dest)
            .await
            .map_err(|e| io_error(e, "during download"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error(e, "during download")),
    }
    tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .await
        .map_err(|e| io_error(e, "during download"))
}

#[cfg(feature = "tokio")]
async fn download_http(
    client: reqwest::Client,
    url: String,
    dest: PathBuf,
    max_bytes: Option<u64>,
) -> Result<(), MdtError> {
    let resp = client.get(&url).send().await?.error_for_status()?;
    if let Some(max) = max_bytes {
        if let Some(len) = resp.content_length() {
            if len > max {
                return Err(MdtError::InvalidManifest(format!(
                    "download response exceeds the expected {max}-byte size"
                )));
            }
        }
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut file = create_download_file(&dest).await?;
    let mut stream = resp.bytes_stream();
    let mut written = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        written = written.saturating_add(chunk.len() as u64);
        if let Some(max) = max_bytes {
            if written > max {
                drop(file);
                let _ = tokio::fs::remove_file(&dest).await;
                return Err(MdtError::InvalidManifest(format!(
                    "download response exceeds the expected {max}-byte size"
                )));
            }
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| io_error(e, "during download"))?;
    }
    file.flush()
        .await
        .map_err(|e| io_error(e, "during download"))?;
    Ok(())
}

#[cfg(feature = "tokio")]
impl Downloader for HttpDownloader {
    fn download<'a>(
        &'a self,
        url: &'a str,
        dest: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<(), MdtError>> + Send + 'a>> {
        let client = self.client.clone();
        let url = url.to_string();
        let dest = dest.to_path_buf();
        Box::pin(download_http(client, url, dest, None))
    }

    fn download_bounded<'a>(
        &'a self,
        url: &'a str,
        dest: &'a Path,
        max_bytes: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), MdtError>> + Send + 'a>> {
        let client = self.client.clone();
        let url = url.to_string();
        let dest = dest.to_path_buf();
        Box::pin(download_http(client, url, dest, max_bytes))
    }

    fn fetch<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, MdtError>> + Send + 'a>> {
        let client = self.client.clone();
        let url = url.to_string();
        Box::pin(async move {
            let resp = client
                .get(&url)
                .timeout(Duration::from_secs(15))
                .send()
                .await?
                .error_for_status()?;
            if let Some(len) = resp.content_length() {
                if len > MAX_METADATA_BYTES as u64 {
                    return Err(MdtError::InvalidManifest(format!(
                        "metadata response exceeds the {MAX_METADATA_BYTES}-byte limit"
                    )));
                }
            }
            let mut buf = Vec::new();
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                if buf.len().saturating_add(chunk.len()) > MAX_METADATA_BYTES {
                    return Err(MdtError::InvalidManifest(format!(
                        "metadata response exceeds the {MAX_METADATA_BYTES}-byte limit"
                    )));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(String::from_utf8_lossy(&buf).into_owned())
        })
    }
}

/// A synchronous [`Downloader`] backed by [`ureq`], for the `blocking` feature.
///
/// It performs the request and file I/O synchronously, then returns a ready future — so the whole
/// pipeline can be driven by `futures::executor::block_on` with no Tokio runtime.
#[cfg(feature = "blocking")]
#[derive(Default)]
pub struct UreqDownloader;

/// Open `dest` for a synchronous download, refusing symlinks and creating exclusively.
#[cfg(feature = "blocking")]
fn create_download_file_sync(dest: &Path) -> Result<std::fs::File, MdtError> {
    match std::fs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(MdtError::UnsafeArchivePath {
                entry: dest.display().to_string(),
                reason: "download destination is a symbolic link",
            });
        }
        Ok(meta) if meta.is_dir() => {
            return Err(MdtError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("download destination is a directory: {}", dest.display()),
            )));
        }
        Ok(_) => std::fs::remove_file(dest).map_err(|e| io_error(e, "during download"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error(e, "during download")),
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|e| io_error(e, "during download"))
}

/// Resolve a redirect `Location` against `base` without depending on the URL crate.
///
/// Handles absolute, scheme-relative (`//host/...`), absolute-path and relative-path forms. The
/// caller re-validates the resulting URL as a public http(s) endpoint before following it.
#[cfg(feature = "blocking")]
fn resolve_redirect_url(base: &str, location: &str) -> Option<String> {
    let location = location.trim();
    if location.is_empty() {
        return None;
    }
    if let Some((scheme, _)) = location.split_once("://") {
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            return Some(location.to_string());
        }
        return None;
    }
    let (scheme, rest) = base.split_once("://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if let Some(proto_relative) = location.strip_prefix("//") {
        return Some(format!("{scheme}://{proto_relative}"));
    }
    if location.starts_with('/') {
        return Some(format!("{scheme}://{authority}{location}"));
    }
    let path_and_rest = &rest[authority_end..];
    let path = path_and_rest.split(['?', '#']).next().unwrap_or("/");
    let directory = match path.rfind('/') {
        Some(index) => &path[..=index],
        None => "/",
    };
    Some(format!("{scheme}://{authority}{directory}{location}"))
}

/// Perform a ureq GET, manually following redirects while re-validating every hop against the
/// SSRF policy (ureq's built-in redirect follower would happily reach loopback/metadata).
#[cfg(feature = "blocking")]
fn ureq_get_safe(url: &str) -> Result<ureq::Response, MdtError> {
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let mut current = url.to_string();
    for _ in 0..=10 {
        let resp = match agent.get(&current).call() {
            Ok(resp) => resp,
            Err(ureq::Error::Status(code, resp)) if (300..400).contains(&code) => resp,
            Err(e) => return Err(e.into()),
        };
        let status = resp.status();
        if !(300..400).contains(&status) {
            return Ok(resp);
        }
        let Some(location) = resp.header("location") else {
            return Ok(resp);
        };
        let Some(next) = resolve_redirect_url(&current, location) else {
            return Err(MdtError::InvalidManifest(
                "redirect to an unsafe or unsupported URL was blocked".to_string(),
            ));
        };
        if !crate::security::is_safe_manifest_url(&next) {
            return Err(MdtError::InvalidManifest(format!(
                "redirect to an unsafe or internal URL was blocked: {:?}",
                redact_credentials(&next)
            )));
        }
        current = next;
    }
    Err(MdtError::InvalidManifest("too many redirects".to_string()))
}

#[cfg(feature = "blocking")]
fn download_ureq(url: &str, dest: &Path, max_bytes: Option<u64>) -> Result<(), MdtError> {
    let resp = ureq_get_safe(url)?;
    if let Some(max) = max_bytes {
        if let Some(len) = resp
            .header("Content-Length")
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            if len > max {
                return Err(MdtError::InvalidManifest(format!(
                    "download response exceeds the expected {max}-byte size"
                )));
            }
        }
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_error(e, "during download"))?;
    }
    let mut out = create_download_file_sync(dest)?;
    let mut reader = resp.into_reader();
    if let Some(max) = max_bytes {
        let mut limited = std::io::Read::take(&mut reader, max.saturating_add(1));
        let written =
            std::io::copy(&mut limited, &mut out).map_err(|e| io_error(e, "during download"))?;
        if written > max {
            drop(out);
            let _ = std::fs::remove_file(dest);
            return Err(MdtError::InvalidManifest(format!(
                "download response exceeds the expected {max}-byte size"
            )));
        }
    } else {
        std::io::copy(&mut reader, &mut out).map_err(|e| io_error(e, "during download"))?;
    }
    Ok(())
}

#[cfg(feature = "blocking")]
impl Downloader for UreqDownloader {
    fn download<'a>(
        &'a self,
        url: &'a str,
        dest: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<(), MdtError>> + Send + 'a>> {
        let url = url.to_string();
        let dest = dest.to_path_buf();
        Box::pin(async move { download_ureq(&url, &dest, None) })
    }

    fn download_bounded<'a>(
        &'a self,
        url: &'a str,
        dest: &'a Path,
        max_bytes: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), MdtError>> + Send + 'a>> {
        let url = url.to_string();
        let dest = dest.to_path_buf();
        Box::pin(async move { download_ureq(&url, &dest, max_bytes) })
    }

    fn fetch<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, MdtError>> + Send + 'a>> {
        let url = url.to_string();
        Box::pin(async move {
            let resp = ureq_get_safe(&url)?;
            let mut reader = std::io::Read::take(resp.into_reader(), MAX_METADATA_BYTES as u64 + 1);
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut reader, &mut buf)
                .map_err(|e| io_error(e, "reading metadata"))?;
            if buf.len() > MAX_METADATA_BYTES {
                return Err(MdtError::InvalidManifest(format!(
                    "metadata response exceeds the {MAX_METADATA_BYTES}-byte limit"
                )));
            }
            Ok(String::from_utf8_lossy(&buf).into_owned())
        })
    }
}

// ===== registry cache =====

/// A content-addressed cache backend (the global registry).
///
/// Keys are SHA-1 hex digests. The default [`FsRegistryCache`] stores each object at
/// `<root>/<hash[0..2]>/<hash>` — the standard Minecraft asset-object layout.
pub trait RegistryCache: Send + Sync {
    /// Whether `hash` is present in the cache.
    fn has(&self, hash: &str) -> bool;
    /// Read the bytes cached under `hash`, if present.
    fn get(&self, hash: &str) -> Option<Vec<u8>>;
    /// Store `data` under `hash`.
    fn put(&self, hash: &str, data: &[u8]) -> std::io::Result<()>;
}

/// The default [`RegistryCache`], backed by the filesystem.
pub struct FsRegistryCache {
    root: PathBuf,
}

impl FsRegistryCache {
    /// Build a filesystem cache rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        FsRegistryCache { root: root.into() }
    }

    fn path(&self, hash: &str) -> Option<PathBuf> {
        // A key that is not a 40-char SHA-1 would panic on `[..2]` or escape the cache root.
        if !is_sha1_hex(hash) {
            return None;
        }
        Some(self.root.join(&hash[..2]).join(hash))
    }
}

impl RegistryCache for FsRegistryCache {
    fn has(&self, hash: &str) -> bool {
        self.path(hash).is_some_and(|path| {
            std::fs::symlink_metadata(path)
                .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
        })
    }

    fn get(&self, hash: &str) -> Option<Vec<u8>> {
        let path = self.path(hash)?;
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return None;
        }
        std::fs::read(path).ok()
    }

    fn put(&self, hash: &str, data: &[u8]) -> std::io::Result<()> {
        use std::io::Write;

        let path = self.path(hash).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cache key must be a 40-character SHA-1 hex digest",
            )
        })?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "refusing to write cache entry through a symbolic link",
                ));
            }
            Ok(meta) if meta.is_dir() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "cache entry path is a directory",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // Write atomically through an exclusive temp file, then rename into place.
        let tmp = crate::io::temp_sibling(&path);
        let result = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            file.write_all(data)?;
            file.flush()?;
            drop(file);
            std::fs::rename(&tmp, &path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_reporter_emits_without_panicking() {
        let reporter = StderrReporter::new();
        reporter.status("hello");
        reporter.debug("resolved https://example.com/a.jar");
        reporter.progress(1, 3);
        reporter.progress(3, 3);
        reporter.progress_bytes(1, 3, 1024);
        reporter.summary(3, 4096, Duration::from_secs(83), Some(("client.jar", 2048)));
        reporter.finish();
    }

    /// A reporter that implements only the required methods, to prove `debug` is additive.
    struct LegacyReporter;

    impl ProgressReporter for LegacyReporter {
        fn status(&self, _line: &str) {}
        fn progress(&self, _done: usize, _total: usize) {}
        fn finish(&self) {}
    }

    #[test]
    fn debug_has_a_no_op_default() {
        // Compiles and does nothing: existing third-party reporters keep working unchanged.
        LegacyReporter.debug("ignored");
    }

    /// The redaction cases live in `tests/redact_credentials.rs`; this pins the chokepoint that
    /// every former `eprintln!` now goes through.
    #[test]
    fn debug_line_redacts_before_handing_the_line_to_the_reporter() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct Capturing(Mutex<Vec<String>>);
        impl ProgressReporter for Capturing {
            fn status(&self, _line: &str) {}
            fn progress(&self, _done: usize, _total: usize) {}
            fn finish(&self) {}
            fn debug(&self, line: &str) {
                self.0.lock().unwrap().push(line.to_string());
            }
        }

        let reporter = Capturing::default();
        debug_line(
            &reporter,
            "GET https://alice:hunter2@mirror.example/a.jar failed",
        );

        let lines = reporter.0.lock().unwrap();
        assert_eq!(lines.len(), 1);
        assert!(
            !lines[0].contains("hunter2") && !lines[0].contains("alice"),
            "the chokepoint leaked a credential: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("https://***:***@mirror.example/a.jar"),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn format_bytes_formats_sizes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(format_bytes(107479040), "102.5 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn format_duration_formats_compactly() {
        assert_eq!(format_duration(Duration::from_secs(0)), "0s");
        assert_eq!(format_duration(Duration::from_secs(59)), "59s");
        assert_eq!(format_duration(Duration::from_secs(83)), "1m23s");
        assert_eq!(format_duration(Duration::from_secs(3723)), "1h2m3s");
    }

    #[test]
    fn fs_registry_cache_rejects_unsafe_keys() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("mdt-cache-hostile-{}-{nonce}", std::process::id()));
        let cache = FsRegistryCache::new(&dir);
        for hostile in [
            "",
            "ab",
            "../escape",
            "../../../../etc/passwd",
            "zz/yy",
            "c:\\x",
        ] {
            assert!(!cache.has(hostile), "{hostile:?}");
            assert!(cache.get(hostile).is_none(), "{hostile:?}");
            let err = cache.put(hostile, b"x").unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{hostile:?}");
        }
        assert!(
            !dir.exists(),
            "invalid keys must not create cache directories"
        );
    }

    #[test]
    fn fs_registry_cache_roundtrips() {
        let dir = std::env::temp_dir().join(format!("mdt-cache-test-{}", std::process::id()));
        let cache = FsRegistryCache::new(&dir);
        let hash = "0123456789abcdef0123456789abcdef01234567";

        assert!(!cache.has(hash));
        cache.put(hash, b"hello").unwrap();
        assert!(cache.has(hash));
        assert_eq!(cache.get(hash), Some(b"hello".to_vec()));

        std::fs::remove_dir_all(&dir).ok();
    }
}
