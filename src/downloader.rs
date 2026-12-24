//! Game-file download and SHA-1 verification.
//!
//! Parses `version.json`, builds concurrent download tasks, verifies every file against its
//! manifest SHA-1, applies mirror rewriting, filters library rules, and extracts natives.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::stream::{self, StreamExt};
use futures::FutureExt;

use crate::customize::{debug_line, redact_credentials, Downloader, ProgressReporter};
use crate::security::{is_safe_manifest_url, is_safe_path_component, is_sha1_hex};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
#[cfg(feature = "tokio")]
use tokio::io::AsyncReadExt;

#[cfg(not(feature = "minimal"))]
use crate::error::io_error;
use crate::error::{FailedDownload, MdtError};
use crate::mirror::Mirror;
use crate::urls::ManifestUrls;

// ===== 1. data structures =====

// Rule parsing/evaluation lives in the dedicated `rules` module; keep these re-exports so the
// historical `mdt::downloader::{Rule, OsRule, evaluate_rules}` paths keep working.
pub use crate::rules::{
    evaluate_rules, evaluate_rules_for, evaluate_rules_with_context, evaluate_rules_with_features,
    OsRule, OsVersionRange, Rule, RuleContext,
};

#[derive(Deserialize, Serialize, Debug, Clone, Default)]
pub struct LibraryDownloads {
    pub artifact: Option<Artifact>,
    pub classifiers: Option<HashMap<String, Artifact>>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Artifact {
    pub path: Option<String>,
    pub sha1: String,
    pub size: u64,
    pub url: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Library {
    pub name: String,
    #[serde(default)]
    pub downloads: LibraryDownloads,
    pub rules: Option<Vec<Rule>>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct AssetIndexInfo {
    pub id: String,
    pub sha1: String,
    pub size: u64,
    pub url: String,
}

/// The parsed Minecraft `version.json` for a single version.
///
/// Returned by [`crate::MdtClient::install_vanilla`] so launchers can inspect the installed
/// version's assets, libraries, and downloads.
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct VersionJson {
    pub id: String,
    #[serde(rename = "assetIndex")]
    pub asset_index: Option<AssetIndexInfo>,
    pub downloads: Option<HashMap<String, Artifact>>,
    #[serde(default)]
    pub libraries: Vec<Library>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct AssetIndex {
    pub objects: HashMap<String, AssetObject>,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AssetObject {
    pub hash: String,
    pub size: u64,
}

// ===== 2. download tasks =====

/// A single file to download and verify.
#[derive(Debug, Clone)]
pub struct DownloadTask {
    pub url: String,
    pub dest_path: PathBuf,
    pub sha1: String,
    pub size: u64,
    /// If set, the downloaded archive is extracted here (used for natives).
    pub extract_to: Option<PathBuf>,
    /// Friendly file name for progress output, e.g. `client.jar`.
    pub label: Option<String>,
    /// Attribution for progress output, e.g. `Minecraft 1.16.5`.
    pub by: Option<String>,
}

// ===== 4. download execution =====

/// Execute a batch of download tasks concurrently, verifying each against its SHA-1.
///
/// An empty task queue is treated as an error rather than a silent success. Progress is reported
/// through `reporter` (`Downloading x/y Component(s) ...` updates, throttled to ~10 per batch).
pub async fn execute_downloads(
    downloader: &dyn Downloader,
    tasks: Vec<DownloadTask>,
    concurrency: usize,
    mirror: &Mirror,
    urls: &ManifestUrls,
    reporter: &dyn ProgressReporter,
) -> Result<(), MdtError> {
    if tasks.is_empty() {
        return Err(MdtError::InvalidManifest(
            "download task queue is empty: the version manifest may be malformed".to_string(),
        ));
    }

    let concurrency = concurrency.max(1);
    let total = tasks.len();
    let total_bytes: u64 = tasks
        .iter()
        .fold(0u64, |acc, task| acc.saturating_add(task.size));
    let report_every = (total / 10).max(1);
    let start = Instant::now();

    let remaining: Arc<AtomicU64> = Arc::new(AtomicU64::new(total_bytes));
    let largest: Arc<Mutex<Option<(String, u64)>>> = Arc::new(Mutex::new(None));
    let downloaded_count: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
    let throttle = Arc::new(Mutex::new(Throttle {
        done: 0,
        next_report: report_every,
    }));
    let failed: Arc<Mutex<Vec<FailedDownload>>> = Arc::new(Mutex::new(Vec::new()));

    reporter.progress_bytes(0, total, total_bytes);

    let results = stream::iter(tasks.into_iter().map(|task| {
        let throttle = Arc::clone(&throttle);
        let failed = Arc::clone(&failed);
        let remaining = Arc::clone(&remaining);
        let largest = Arc::clone(&largest);
        let downloaded_count = Arc::clone(&downloaded_count);
        let label = task.label.clone();
        let by = task.by.clone();
        let size = task.size;
        let file_name = task
            .dest_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string);
        download_single_file(task, mirror, urls, downloader, failed, reporter).map(move |res| {
            let downloaded = matches!(&res, Ok(true));
            if downloaded {
                downloaded_count.fetch_add(1, Ordering::Relaxed);
                let name = label.clone().or_else(|| file_name.clone());
                if let Some(name) = name {
                    let mut l = largest.lock().unwrap();
                    if l.as_ref().map_or(true, |(_, s)| size > *s) {
                        *l = Some((name, size));
                    }
                }
            }
            let prev = remaining.fetch_sub(size, Ordering::Relaxed);
            let rem = prev.saturating_sub(size);

            let mut t = throttle.lock().unwrap();
            t.done += 1;
            let done = t.done;
            let report = done >= t.next_report || done == total;
            if report {
                t.next_report = done + report_every;
            }
            drop(t);

            if downloaded {
                if let (Some(label), Some(by)) = (&label, &by) {
                    reporter.status(&format!("Downloaded {label} by {by}"));
                }
            }
            if report {
                reporter.progress_bytes(done, total, rem);
            }
            res
        })
    }))
    .buffer_unordered(concurrency)
    .collect::<Vec<_>>()
    .await;

    // Batch summary, then flush the pinned progress line.
    let downloaded_count = downloaded_count.load(Ordering::Relaxed) as usize;
    let largest = largest.lock().unwrap().take();
    reporter.summary(
        downloaded_count,
        total_bytes,
        start.elapsed(),
        largest.as_ref().map(|(n, s)| (n.as_str(), *s)),
    );
    reporter.finish();

    // Fatal errors (local I/O, native extraction) fail the whole batch; file-level network
    // failures were already soft-handled and recorded in `failed`.
    for res in results {
        res?;
    }

    let failed = failed.lock().unwrap();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(MdtError::PartialDownloadFailed(failed.clone()))
    }
}

/// Progress throttling state for [`execute_downloads`].
struct Throttle {
    done: usize,
    next_report: usize,
}

/// Stream a file in chunks and compute its SHA-1, avoiding loading the whole file into memory.
async fn sha1_file(path: &Path) -> Result<String, MdtError> {
    #[cfg(not(feature = "tokio"))]
    {
        use std::io::Read;
        let mut file = std::fs::File::open(path)
            .map_err(|e| MdtError::IoError(e).context(format!("opening {}", path.display())))?;
        let mut hasher = Sha1::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()))
    }

    #[cfg(feature = "tokio")]
    {
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|e| MdtError::IoError(e).context(format!("opening {}", path.display())))?;
        let mut reader = tokio::io::BufReader::new(file);
        let mut hasher = Sha1::new();
        let mut buf = vec![0u8; 8192];
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()))
    }
}

/// Download a single file and verify its SHA-1, trying a chain of URLs until one works.
///
/// Order: active mirror → opposite mirror → original upstream. One 403ing mirror won't kill the
/// download; the file is retried from the next source.
async fn download_file_stream(
    task: &DownloadTask,
    mirror: &Mirror,
    urls: &ManifestUrls,
    downloader: &dyn Downloader,
) -> Result<(), MdtError> {
    let candidates = fallback_urls(task, mirror, urls);
    download_from_candidates(task, &candidates, downloader).await
}

/// Try each candidate URL in order, verifying SHA-1, and return the first success.
async fn download_from_candidates(
    task: &DownloadTask,
    candidates: &[String],
    downloader: &dyn Downloader,
) -> Result<(), MdtError> {
    let mut last_err: Option<MdtError> = None;

    for url in candidates {
        match download_from_url(task, url, downloader).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                // Remove any partial file so the next candidate (or a later pre-check) doesn't
                // mistake a truncated download for a complete one.
                let _ = crate::io::remove_file(&task.dest_path).await;
                last_err = Some(e);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        MdtError::InvalidManifest(format!("no reachable source for {}", task.url))
    }))
}

/// Build the deduplicated fallback URL chain for a task.
///
/// Order: active mirror → opposite mirror → original upstream. The original URL is always the
/// last resort, so a download can still succeed if every mirror is down or misconfigured.
fn fallback_urls(task: &DownloadTask, mirror: &Mirror, urls: &ManifestUrls) -> Vec<String> {
    let other = mirror.other();
    let mut candidates = Vec::with_capacity(3);

    let primary = urls.apply_mirror(&task.url, mirror);
    if !candidates.contains(&primary) {
        candidates.push(primary);
    }

    // The opposite mirror is always built-in, but don't drop the upstream fallback if its
    // lookup fails.
    if let Ok(other_urls) = ManifestUrls::try_new(&other) {
        let secondary = other_urls.apply_mirror(&task.url, &other);
        if !candidates.contains(&secondary) {
            candidates.push(secondary);
        }
    }

    if !candidates.contains(&task.url) {
        candidates.push(task.url.clone());
    }

    candidates
}

/// Stream `url` into a temporary sibling of `task.dest_path`, verify its SHA-1, then move it into
/// place — so the final cache never holds a partial or unverified file.
async fn download_from_url(
    task: &DownloadTask,
    url: &str,
    downloader: &dyn Downloader,
) -> Result<(), MdtError> {
    let tmp = temp_path(&task.dest_path);

    let result = async {
        let max_bytes = (task.size > 0).then_some(task.size);
        downloader.download_bounded(url, &tmp, max_bytes).await?;
        // A custom transport could have created a symlink; never hash or move a link.
        if crate::safe_path::is_symlink(&tmp) {
            return Err(MdtError::UnsafeArchivePath {
                entry: tmp.display().to_string(),
                reason: "download destination is a symbolic link",
            });
        }
        // Enforce the manifest-declared size before hashing, so an oversized response cannot make
        // us read an arbitrarily large file just to discover it is wrong.
        if task.size > 0 {
            let meta = crate::io::metadata(&tmp).await?;
            if meta.len() != task.size {
                return Err(MdtError::ChecksumMismatch {
                    path: task.dest_path.display().to_string(),
                    expected: format!("{} (size {} bytes)", task.sha1, task.size),
                    actual: format!("size {} bytes", meta.len()),
                });
            }
        }
        let actual = sha1_file(&tmp).await?;
        if actual != task.sha1 {
            return Err(MdtError::ChecksumMismatch {
                path: task.dest_path.display().to_string(),
                expected: task.sha1.clone(),
                actual,
            });
        }
        if crate::safe_path::is_symlink(&task.dest_path) {
            return Err(MdtError::UnsafeArchivePath {
                entry: task.dest_path.display().to_string(),
                reason: "destination is a symbolic link",
            });
        }
        crate::io::rename(&tmp, &task.dest_path).await?;
        Ok::<_, MdtError>(())
    }
    .await;

    if result.is_err() {
        let _ = crate::io::remove_file(&tmp).await;
    }
    result
}

/// The temporary sibling path used while a file is being downloaded and verified.
fn temp_path(dest: &Path) -> PathBuf {
    crate::io::temp_sibling(dest)
}

/// How many times to retry a failed download (after the initial attempt) before soft-failing it.
const MAX_DOWNLOAD_RETRIES: u32 = 3;

/// A small (0..250ms) jitter derived from the clock, used to spread out retry storms without a
/// `rand` dependency.
#[cfg(not(test))]
fn jitter_millis() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    u64::from(nanos % 250)
}

/// How long to wait before retry number `attempt` (1-based): 1s, 2s, 4s plus jitter.
///
/// Returns zero under `cfg(test)`: a soft-failure test must not spend seven seconds asleep to
/// observe a code path whose timing is irrelevant to it.
fn retry_backoff(attempt: u32) -> Duration {
    #[cfg(test)]
    {
        let _ = attempt;
        Duration::ZERO
    }
    #[cfg(not(test))]
    {
        Duration::from_secs(1u64 << (attempt - 1)) + Duration::from_millis(jitter_millis())
    }
}

/// Download a file with exponential backoff, deleting any partial file between attempts.
async fn download_with_retries(
    task: &DownloadTask,
    mirror: &Mirror,
    urls: &ManifestUrls,
    downloader: &dyn Downloader,
) -> Result<(), MdtError> {
    let mut last_err = None;
    for attempt in 0..=MAX_DOWNLOAD_RETRIES {
        if attempt > 0 {
            crate::io::sleep(retry_backoff(attempt)).await;
        }
        match download_file_stream(task, mirror, urls, downloader).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                let _ = crate::io::remove_file(&task.dest_path).await;
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        MdtError::InvalidManifest(format!("download failed with no error for {}", task.url))
    }))
}

/// Download a single file, skipping if it already exists with a matching SHA-1, then extract
/// natives when requested. Returns `true` when a fresh copy was actually downloaded.
///
/// File-level network failures are retried with backoff and then *soft-failed* (a
/// [`FailedDownload`] carrying the underlying reason is pushed onto `failed` and `Ok(false)` is
/// returned) so one bad asset never kills the whole batch.
async fn download_single_file(
    task: DownloadTask,
    mirror: &Mirror,
    urls: &ManifestUrls,
    downloader: &dyn Downloader,
    failed: Arc<Mutex<Vec<FailedDownload>>>,
    reporter: &dyn ProgressReporter,
) -> Result<bool, MdtError> {
    // 1. Pre-check: skip if the file already exists and its SHA-1 matches. A symlink at the
    // destination (even one pointing at a matching file) is untrusted and removed rather than read.
    let mut need_download = true;
    match crate::io::symlink_metadata(&task.dest_path).await {
        Ok(meta) if meta.file_type().is_symlink() => {
            crate::io::remove_file(&task.dest_path).await?;
        }
        Ok(meta) if meta.is_file() => {
            if meta.len() == task.size {
                let hash = sha1_file(&task.dest_path).await?;
                if hash == task.sha1 {
                    need_download = false;
                }
            }
            if need_download {
                crate::io::remove_file(&task.dest_path).await?;
            }
        }
        Ok(meta) if meta.is_dir() => {
            return Err(MdtError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("destination is a directory: {}", task.dest_path.display()),
            )));
        }
        Ok(_) => {
            crate::io::remove_file(&task.dest_path).await?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    // 2. Download if necessary, retrying transient failures with exponential backoff.
    if need_download {
        if let Some(parent) = task.dest_path.parent() {
            crate::io::create_dir_all(parent).await?;
        }
        if let Err(e) = download_with_retries(&task, mirror, urls, downloader).await {
            // Keep the reason: an upper layer must be able to tell a 404 from a full disk.
            let reason = redact_credentials(&e.to_string());
            debug_line(
                reporter,
                &format!(
                    "WARN: Failed to download {} after {MAX_DOWNLOAD_RETRIES} retries ({reason}). Skipping...",
                    task.url
                ),
            );
            failed
                .lock()
                .unwrap()
                .push(FailedDownload::new(task.url.clone(), reason));
            return Ok(false);
        }
    }

    // 3. Extract natives if requested.
    #[cfg(not(feature = "minimal"))]
    if let Some(extract_dir) = task.extract_to {
        if crate::safe_path::is_symlink(&extract_dir) {
            return Err(MdtError::UnsafeArchivePath {
                entry: extract_dir.display().to_string(),
                reason: "extraction root is a symbolic link",
            });
        }
        let dest_path = task.dest_path.clone();
        crate::io::spawn_blocking(move || -> Result<(), MdtError> {
            let file = std::fs::File::open(&dest_path).map_err(|e| {
                MdtError::IoError(e).context(format!("opening natives jar {}", dest_path.display()))
            })?;
            let mut archive = zip::ZipArchive::new(file)?;
            if archive.len() > crate::safe_path::MAX_ARCHIVE_ENTRIES {
                return Err(MdtError::UnsafeArchivePath {
                    entry: "natives.jar".to_string(),
                    reason: "archive contains too many entries",
                });
            }
            let mut remaining_total = crate::safe_path::MAX_ARCHIVE_TOTAL_BYTES;

            for i in 0..archive.len() {
                let mut entry = archive.by_index(i)?;
                let name = entry.name()?.into_owned();

                if entry.is_dir() || name.starts_with("META-INF/") || name.starts_with("META-INF\\")
                {
                    continue;
                }

                // A natives JAR is third-party input: reject absolute paths, `..` components,
                // Windows drive/ADS prefixes and NUL bytes before writing anything. The first
                // unsafe entry aborts the extraction.
                let out_path = crate::safe_path::validate_extract_path(&extract_dir, &name)?;
                crate::safe_path::reject_symlink_ancestors(&extract_dir, &out_path)?;
                if let Some(p) = out_path.parent() {
                    std::fs::create_dir_all(p)?;
                }
                // Never follow a symlink planted at the destination, and create the file exclusively.
                let mut out_file =
                    crate::safe_path::create_extract_file(&out_path).map_err(|e| match e {
                        MdtError::IoError(io) => {
                            io_error(io, format!("extracting native {}", out_path.display()))
                        }
                        other => other,
                    })?;
                crate::safe_path::copy_entry_limited(
                    &mut entry,
                    &mut out_file,
                    &name,
                    &mut remaining_total,
                )
                .map_err(|e| match e {
                    MdtError::IoError(io) => {
                        io_error(io, format!("extracting native {}", out_path.display()))
                    }
                    other => other,
                })?;
            }
            Ok(())
        })
        .await??;
    }

    Ok(need_download)
}

// ===== 5. task generators =====

/// The last path component of a Maven-relative path (e.g. `a/b/lib.jar` → `lib.jar`).
fn maven_file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Build download tasks from a parsed version JSON (client JAR, libraries, asset index).
///
/// Rule evaluation uses the detected host environment with all launcher features off. Use
/// [`build_tasks_from_version_json_with_context`] to supply custom OS/feature values.
pub fn build_tasks_from_version_json(
    version_json: &VersionJson,
    root_dir: &Path,
) -> Vec<DownloadTask> {
    build_tasks_from_version_json_with_context(version_json, root_dir, &RuleContext::current())
}

/// Build download tasks from a parsed version JSON using an explicit rule context (OS, OS version
/// and launcher feature flags).
pub fn build_tasks_from_version_json_with_context(
    version_json: &VersionJson,
    root_dir: &Path,
    context: &RuleContext,
) -> Vec<DownloadTask> {
    let mut tasks = Vec::new();
    // The version id becomes a directory name (`versions/<id>/<id>.jar`, `versions/<id>-natives`).
    // It arrives in a remote JSON, so a crafted `../../x` must never be joined onto the root.
    if !is_safe_path_component(&version_json.id) {
        return tasks;
    }
    let by = format!("Minecraft {}", version_json.id);
    let libraries_dir = root_dir.join("libraries");

    // A version JSON is remote input. Every task is admitted only when its SHA-1 is a real digest,
    // its URL is a public http(s) endpoint (not cloud metadata / localhost / LAN), and its
    // Maven-relative path stays inside `libraries/` — otherwise the downloader would happily verify
    // nothing, proxy SSRF requests or write wherever the manifest says.
    let push = |tasks: &mut Vec<DownloadTask>,
                url: &str,
                dest_path: PathBuf,
                sha1: &str,
                size: u64,
                label: Option<String>,
                extract_to: Option<PathBuf>| {
        if !is_sha1_hex(sha1) || !is_safe_manifest_url(url) {
            return;
        }
        tasks.push(DownloadTask {
            url: url.to_string(),
            dest_path,
            sha1: sha1.to_string(),
            size,
            extract_to,
            label,
            by: Some(by.clone()),
        });
    };

    // 1. client.jar
    if let Some(downloads) = &version_json.downloads {
        if let Some(client) = downloads.get("client") {
            push(
                &mut tasks,
                &client.url,
                root_dir
                    .join("versions")
                    .join(&version_json.id)
                    .join(format!("{}.jar", version_json.id)),
                &client.sha1,
                client.size,
                Some("client.jar".to_string()),
                None,
            );
        }
    }

    // 2. libraries
    let natives_dir = root_dir
        .join("versions")
        .join(&version_json.id)
        .join(format!("{}-natives", version_json.id));
    let os_name = context.os_name.as_str();

    for lib in &version_json.libraries {
        if !evaluate_rules_with_context(&lib.rules, context) {
            continue;
        }

        if let Some(artifact) = &lib.downloads.artifact {
            if let Some(path) = &artifact.path {
                if let Ok(dest) = crate::safe_path::validate_extract_path(&libraries_dir, path) {
                    push(
                        &mut tasks,
                        &artifact.url,
                        dest,
                        &artifact.sha1,
                        artifact.size,
                        Some(maven_file_name(path).to_string()),
                        None,
                    );
                }
            }
        }

        if let Some(classifiers) = &lib.downloads.classifiers {
            let native_key = match os_name {
                "windows" => "natives-windows",
                "macos" => "natives-macos",
                "linux" => "natives-linux",
                _ => "",
            };

            let native_artifact = classifiers
                .iter()
                .find(|(key, _)| key.starts_with(native_key))
                .map(|(_, art)| art);

            if let Some(art) = native_artifact {
                if let Some(path) = &art.path {
                    if let Ok(dest) = crate::safe_path::validate_extract_path(&libraries_dir, path)
                    {
                        push(
                            &mut tasks,
                            &art.url,
                            dest,
                            &art.sha1,
                            art.size,
                            Some(maven_file_name(path).to_string()),
                            Some(natives_dir.clone()),
                        );
                    }
                }
            }
        }
    }

    // The asset index is NOT downloaded here: `AssetRegistry::fetch_and_sync` fetches it through
    // the global `index/` cache (so it is cached and verified separately from the file downloads).

    tasks
}

/// Build download tasks for a set of asset objects into `objects_dir`.
pub fn build_tasks_from_assets(objects: &[AssetObject], objects_dir: &Path) -> Vec<DownloadTask> {
    objects
        .iter()
        .filter(|object| is_sha1_hex(&object.hash))
        .map(|object| {
            let prefix = &object.hash[..2];
            DownloadTask {
                url: format!(
                    "https://resources.download.minecraft.net/{prefix}/{}",
                    object.hash
                ),
                dest_path: objects_dir.join(prefix).join(&object.hash),
                sha1: object.hash.clone(),
                size: object.size,
                extract_to: None,
                // Assets are numerous; count them in the progress bar but skip per-file lines.
                label: None,
                by: None,
            }
        })
        .collect()
}

/// Build download tasks for every asset object in an asset index.
pub fn build_tasks_from_asset_index(
    asset_index: &AssetIndex,
    root_dir: &Path,
) -> Vec<DownloadTask> {
    let objects: Vec<AssetObject> = asset_index.objects.values().cloned().collect();
    build_tasks_from_assets(&objects, &root_dir.join("assets").join("objects"))
}

// ===== tests =====

#[cfg(test)]
mod tests {
    #![cfg_attr(not(feature = "tokio"), allow(dead_code, unused_imports))]
    use super::{
        download_from_candidates, download_from_url, execute_downloads, fallback_urls, DownloadTask,
    };
    #[cfg(feature = "tokio")]
    use crate::customize::HttpDownloader;
    use crate::customize::{ProgressReporter, StderrReporter};
    use crate::error::MdtError;
    use crate::mirror::Mirror;
    use crate::urls::ManifestUrls;
    use sha1::{Digest, Sha1};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    #[cfg(feature = "tokio")]
    use wiremock::matchers::{method, path};
    #[cfg(feature = "tokio")]
    use wiremock::{Mock, MockServer, ResponseTemplate};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_path(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("mdt-{tag}-{}-{n}", std::process::id()))
    }

    fn sha1_hex(content: &[u8]) -> String {
        hex::encode(Sha1::digest(content))
    }

    fn test_task(url: &str, dest: &Path, content: &[u8]) -> DownloadTask {
        DownloadTask {
            url: url.to_string(),
            dest_path: dest.to_path_buf(),
            sha1: sha1_hex(content),
            size: content.len() as u64,
            extract_to: None,
            label: None,
            by: None,
        }
    }

    /// A downloader over an HTTP client that ignores any system proxy, so tests always reach the
    /// local mock server (reqwest 0.13 otherwise routes through the OS proxy, which 404s `127.0.0.1`).
    #[cfg(feature = "tokio")]
    fn test_client() -> HttpDownloader {
        HttpDownloader::new(reqwest::Client::builder().no_proxy().build().unwrap())
    }

    // ===== fallback_urls =====

    #[test]
    fn fallback_urls_bmclapi_prefers_mirror_then_upstream() {
        let upstream = "https://libraries.minecraft.net/com/example/lib/1.0/lib-1.0.jar";
        let task = test_task(upstream, &unique_path("fb-bmc"), b"x");
        let urls = ManifestUrls::try_new(&Mirror::BMCLAPI).unwrap();
        let chain = fallback_urls(&task, &Mirror::BMCLAPI, &urls);

        assert_eq!(chain.len(), 2, "mirror + upstream, deduped: {chain:?}");
        assert!(
            chain[0].starts_with("https://bmclapi2.bangbang93.com/maven/"),
            "first candidate should be the mirror: {}",
            chain[0]
        );
        assert_eq!(chain[1], upstream);
    }

    #[test]
    fn fallback_urls_mojang_prefers_upstream_then_mirror() {
        let upstream = "https://libraries.minecraft.net/com/example/lib/1.0/lib-1.0.jar";
        let task = test_task(upstream, &unique_path("fb-mojang"), b"x");
        let urls = ManifestUrls::try_new(&Mirror::Mojang).unwrap();
        let chain = fallback_urls(&task, &Mirror::Mojang, &urls);

        assert_eq!(chain.len(), 2, "{chain:?}");
        assert_eq!(chain[0], upstream);
        assert!(chain[1].starts_with("https://bmclapi2.bangbang93.com/maven/"));
    }

    #[test]
    fn fallback_urls_custom_mirror_falls_back_to_bmclapi_then_upstream() {
        let upstream = "https://libraries.minecraft.net/com/example/lib/1.0/lib-1.0.jar";
        let task = test_task(upstream, &unique_path("fb-custom"), b"x");
        // The URL table itself is irrelevant to `apply_mirror` (it keys off the mirror name);
        // any valid table works here.
        let urls = ManifestUrls::try_new(&Mirror::BMCLAPI).unwrap();
        let chain = fallback_urls(&task, &Mirror::Custom("undeclared".into()), &urls);

        // An undeclared custom mirror has no rewrite rules, so its "primary" is the original
        // URL, followed by BMCLAPI (`other()`), with the upstream deduped away.
        assert_eq!(chain.len(), 2, "{chain:?}");
        assert_eq!(chain[0], upstream);
        assert!(chain[1].starts_with("https://bmclapi2.bangbang93.com/maven/"));
    }

    #[test]
    fn fallback_urls_never_contains_duplicates() {
        // Under Mojang, `apply_mirror` is the identity, so the "mirror" candidate equals the
        // original upstream; the chain must collapse them into a single entry.
        let url = "https://resources.download.minecraft.net/ab/abcdef0123456789";
        let task = test_task(url, &unique_path("fb-dedup"), b"x");
        let urls = ManifestUrls::try_new(&Mirror::Mojang).unwrap();
        let chain = fallback_urls(&task, &Mirror::Mojang, &urls);

        let mut seen = HashMap::new();
        for u in &chain {
            assert!(!seen.contains_key(u), "duplicate candidate URL: {u}");
            seen.insert(u.clone(), ());
        }
    }

    // ===== download_from_url =====

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn download_from_url_writes_and_verifies() {
        let server = MockServer::start().await;
        let content = b"hello mdt, this is a jar".to_vec();
        Mock::given(method("GET"))
            .and(path("/ok.jar"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(content.clone()))
            .mount(&server)
            .await;

        let dest = unique_path("dl-ok");
        let task = test_task(&format!("{}/ok.jar", server.uri()), &dest, &content);
        let http = test_client();

        download_from_url(&task, &task.url, &http).await.unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), content);
        let _ = std::fs::remove_file(&dest);
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn download_from_url_403_is_network_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/deny.jar"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;

        let dest = unique_path("dl-403");
        let content = b"expected".to_vec();
        let task = test_task(&format!("{}/deny.jar", server.uri()), &dest, &content);
        let http = test_client();

        let err = download_from_url(&task, &task.url, &http)
            .await
            .unwrap_err();
        assert!(matches!(err, MdtError::NetworkError(_)), "got {err:?}");
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn download_from_url_checksum_mismatch_removes_file() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/tampered.jar"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"tampered-bytes".to_vec()))
            .mount(&server)
            .await;

        let dest = unique_path("dl-tampered");
        let content = b"expected-bytes".to_vec();
        let task = test_task(&format!("{}/tampered.jar", server.uri()), &dest, &content);
        let http = test_client();

        let err = download_from_url(&task, &task.url, &http)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MdtError::ChecksumMismatch { .. }),
            "got {err:?}"
        );
        assert!(!dest.exists(), "corrupt file should be removed");
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn download_from_url_rejects_oversized_body() {
        let server = MockServer::start().await;
        let content = vec![b'x'; 1024];
        Mock::given(method("GET"))
            .and(path("/huge.jar"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(content.clone()))
            .mount(&server)
            .await;

        let dest = unique_path("dl-oversized");
        let mut task = test_task(&format!("{}/huge.jar", server.uri()), &dest, &content);
        task.size = 16; // server sends far more than the manifest declared
        let http = test_client();

        let err = download_from_url(&task, &task.url, &http)
            .await
            .unwrap_err();
        assert!(matches!(err, MdtError::InvalidManifest(_)), "got {err:?}");
        assert!(!dest.exists(), "oversized download must not be installed");
    }

    // ===== download_from_candidates (fallback loop) =====

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn download_candidates_falls_back_after_403() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/primary.jar"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let content = b"served by the fallback".to_vec();
        Mock::given(method("GET"))
            .and(path("/fallback.jar"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(content.clone()))
            .mount(&server)
            .await;

        let dest = unique_path("cands-403");
        let task = test_task(&format!("{}/primary.jar", server.uri()), &dest, &content);
        let candidates = vec![
            format!("{}/primary.jar", server.uri()),
            format!("{}/fallback.jar", server.uri()),
        ];
        let http = test_client();

        download_from_candidates(&task, &candidates, &http)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), content);
        let _ = std::fs::remove_file(&dest);
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn download_candidates_falls_back_after_checksum_mismatch() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bad.jar"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"wrong".to_vec()))
            .mount(&server)
            .await;
        let content = b"correct-bytes".to_vec();
        Mock::given(method("GET"))
            .and(path("/good.jar"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(content.clone()))
            .mount(&server)
            .await;

        let dest = unique_path("cands-sha");
        let task = test_task(&format!("{}/bad.jar", server.uri()), &dest, &content);
        let candidates = vec![
            format!("{}/bad.jar", server.uri()),
            format!("{}/good.jar", server.uri()),
        ];
        let http = test_client();

        download_from_candidates(&task, &candidates, &http)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), content);
        let _ = std::fs::remove_file(&dest);
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn download_candidates_returns_last_error_when_all_fail() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/a.jar"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/b.jar"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let dest = unique_path("cands-allfail");
        let content = b"unreachable".to_vec();
        let task = test_task(&format!("{}/a.jar", server.uri()), &dest, &content);
        let candidates = vec![
            format!("{}/a.jar", server.uri()),
            format!("{}/b.jar", server.uri()),
        ];
        let http = test_client();

        let err = download_from_candidates(&task, &candidates, &http)
            .await
            .unwrap_err();
        assert!(matches!(err, MdtError::NetworkError(_)), "got {err:?}");
        assert!(!dest.exists(), "no partial file should remain");
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn download_candidates_empty_list_is_invalid_manifest() {
        let dest = unique_path("cands-empty");
        let content = b"x".to_vec();
        let task = test_task("https://example.invalid/lib.jar", &dest, &content);
        let http = test_client();

        let err = download_from_candidates(&task, &[], &http)
            .await
            .unwrap_err();
        assert!(matches!(err, MdtError::InvalidManifest(_)), "got {err:?}");
    }

    // ===== execute_downloads (concurrency path) =====

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn execute_downloads_downloads_and_verifies_concurrently() {
        let server = MockServer::start().await;
        let content_a = b"asset a".to_vec();
        let content_b = b"asset b".to_vec();
        Mock::given(method("GET"))
            .and(path("/a.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(content_a.clone()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/b.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(content_b.clone()))
            .mount(&server)
            .await;

        let dest_a = unique_path("exec-a");
        let dest_b = unique_path("exec-b");
        let task_a = test_task(&format!("{}/a.bin", server.uri()), &dest_a, &content_a);
        let task_b = test_task(&format!("{}/b.bin", server.uri()), &dest_b, &content_b);

        let urls = ManifestUrls::try_new(&Mirror::Mojang).unwrap();
        let http = test_client();

        execute_downloads(
            &http,
            vec![task_a, task_b],
            2,
            &Mirror::Mojang,
            &urls,
            &StderrReporter::default(),
        )
        .await
        .unwrap();

        assert_eq!(std::fs::read(&dest_a).unwrap(), content_a);
        assert_eq!(std::fs::read(&dest_b).unwrap(), content_b);
        let _ = std::fs::remove_file(&dest_a);
        let _ = std::fs::remove_file(&dest_b);
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn execute_downloads_empty_tasks_is_error() {
        let urls = ManifestUrls::try_new(&Mirror::Mojang).unwrap();
        let http = test_client();
        let err = execute_downloads(
            &http,
            vec![],
            3,
            &Mirror::Mojang,
            &urls,
            &StderrReporter::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, MdtError::InvalidManifest(_)), "got {err:?}");
    }

    #[derive(Default)]
    struct CollectingReporter {
        events: std::sync::Mutex<Vec<String>>,
    }

    impl ProgressReporter for CollectingReporter {
        fn status(&self, line: &str) {
            self.events.lock().unwrap().push(format!("status:{line}"));
        }
        fn progress(&self, done: usize, total: usize) {
            self.events
                .lock()
                .unwrap()
                .push(format!("progress:{done}/{total}"));
        }
        fn progress_bytes(&self, done: usize, total: usize, remaining: u64) {
            self.events
                .lock()
                .unwrap()
                .push(format!("progress_bytes:{done}/{total}/{remaining}"));
        }
        fn summary(
            &self,
            count: usize,
            bytes: u64,
            _elapsed: std::time::Duration,
            _largest: Option<(&str, u64)>,
        ) {
            self.events
                .lock()
                .unwrap()
                .push(format!("summary:{count}/{bytes}"));
        }
        fn finish(&self) {
            self.events.lock().unwrap().push("finish".to_string());
        }
        fn debug(&self, line: &str) {
            self.events.lock().unwrap().push(format!("debug:{line}"));
        }
    }

    /// A transport that always fails, so the soft-failure path can be tested without a network.
    #[cfg(feature = "tokio")]
    struct FailingDownloader;

    #[cfg(feature = "tokio")]
    impl crate::customize::Downloader for FailingDownloader {
        fn download<'a>(
            &'a self,
            _url: &'a str,
            _dest: &'a Path,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), MdtError>> + Send + 'a>>
        {
            Box::pin(async {
                Err(MdtError::IoError(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "access is denied",
                )))
            })
        }

        fn fetch<'a>(
            &'a self,
            _url: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<String, MdtError>> + Send + 'a>,
        > {
            Box::pin(async { Err(MdtError::InvalidManifest("unused in this test".to_string())) })
        }
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn soft_failed_download_records_reason_and_reports_redacted_debug() {
        let url = "https://alice:hunter2@mirror.example/client.jar";
        let dest = unique_path("soft-fail");
        let mut task = test_task(url, &dest, b"x");
        task.sha1 = "0".repeat(40);

        let urls = ManifestUrls::try_new(&Mirror::Mojang).unwrap();
        let reporter = CollectingReporter::default();

        let err = execute_downloads(
            &FailingDownloader,
            vec![task],
            1,
            &Mirror::Mojang,
            &urls,
            &reporter,
        )
        .await
        .expect_err("every attempt fails, so the batch reports a partial failure");

        match err {
            MdtError::PartialDownloadFailed(failures) => {
                assert_eq!(failures.len(), 1, "{failures:?}");
                assert_eq!(failures[0].url, url);
                assert!(
                    failures[0].reason.contains("access is denied"),
                    "reason must carry the underlying error: {}",
                    failures[0].reason
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let events = reporter.events.lock().unwrap();
        let debug: Vec<&str> = events
            .iter()
            .filter_map(|e| e.strip_prefix("debug:"))
            .collect();
        assert_eq!(debug.len(), 1, "{events:?}");
        assert!(debug[0].contains("Failed to download"), "{}", debug[0]);
        assert!(debug[0].contains("access is denied"), "{}", debug[0]);
        assert!(
            !debug[0].contains("hunter2") && !debug[0].contains("alice"),
            "the debug line leaked the credential: {}",
            debug[0]
        );

        let _ = std::fs::remove_file(&dest);
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn execute_downloads_reports_through_custom_reporter() {
        let server = MockServer::start().await;
        let content = b"asset".to_vec();
        Mock::given(method("GET"))
            .and(path("/a.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(content.clone()))
            .mount(&server)
            .await;

        let dest = unique_path("reporter");
        let task = test_task(&format!("{}/a.bin", server.uri()), &dest, &content);
        let mut task = task;
        task.label = Some("a.bin".to_string());
        task.by = Some("Minecraft 1.20.1".to_string());

        let urls = ManifestUrls::try_new(&Mirror::Mojang).unwrap();
        let http = test_client();
        let reporter = CollectingReporter::default();

        execute_downloads(&http, vec![task], 1, &Mirror::Mojang, &urls, &reporter)
            .await
            .unwrap();

        let events = reporter.events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|e| e == "status:Downloaded a.bin by Minecraft 1.20.1"),
            "{events:?}"
        );
        assert!(
            events.iter().any(|e| e == "progress_bytes:1/1/0"),
            "{events:?}"
        );
        assert!(events.iter().any(|e| e == "summary:1/5"), "{events:?}");
        assert!(events.iter().any(|e| e == "finish"), "{events:?}");

        let _ = std::fs::remove_file(&dest);
    }

    // ===== natives extraction (Zip Slip) =====

    #[cfg(all(feature = "tokio", not(feature = "minimal")))]
    /// Build ZIP bytes in memory containing exactly `entries`.
    fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;

        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buf);
            for (name, data) in entries {
                writer
                    .start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }
        buf.into_inner()
    }

    #[cfg(all(feature = "tokio", not(feature = "minimal")))]
    /// Serve `jar` over a mock server and run one download task with natives extraction enabled.
    async fn run_natives_extract(jar: Vec<u8>, natives: &Path) -> (Result<(), MdtError>, PathBuf) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/natives.jar"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(jar.clone()))
            .mount(&server)
            .await;

        let dest = unique_path("natives-jar");
        let mut task = test_task(&format!("{}/natives.jar", server.uri()), &dest, &jar);
        task.extract_to = Some(natives.to_path_buf());

        let urls = ManifestUrls::try_new(&Mirror::Mojang).unwrap();
        let http = test_client();
        let reporter = CollectingReporter::default();
        let result =
            execute_downloads(&http, vec![task], 1, &Mirror::Mojang, &urls, &reporter).await;
        (result, dest)
    }

    #[cfg(all(feature = "tokio", not(feature = "minimal")))]
    #[tokio::test]
    async fn extract_natives_rejects_zip_slip_entry() {
        // Negative test: `../escape.txt` would be written two levels above the natives directory.
        let dir = tempfile::tempdir().unwrap();
        let natives = dir
            .path()
            .join("versions")
            .join("1.20.1")
            .join("1.20.1-natives");
        let jar = zip_bytes(&[("../escape.txt", b"pwned")]);

        let (result, dest) = run_natives_extract(jar, &natives).await;

        let err = result.expect_err("zip slip must be rejected");
        assert!(
            matches!(err, MdtError::UnsafeArchivePath { .. }),
            "got {err:?}"
        );
        assert!(
            !dir.path().join("versions").join("escape.txt").exists(),
            "the traversal target must not be created"
        );
        let _ = std::fs::remove_file(&dest);
    }

    #[cfg(all(feature = "tokio", not(feature = "minimal")))]
    #[tokio::test]
    async fn extract_natives_rejects_absolute_entry() {
        let dir = tempfile::tempdir().unwrap();
        let natives = dir.path().join("natives");
        let jar = zip_bytes(&[("/tmp/mdt-natives-escape.txt", b"pwned")]);

        let (result, dest) = run_natives_extract(jar, &natives).await;

        let err = result.expect_err("absolute entry must be rejected");
        assert!(
            matches!(err, MdtError::UnsafeArchivePath { .. }),
            "got {err:?}"
        );
        let _ = std::fs::remove_file(&dest);
    }

    #[cfg(all(feature = "tokio", not(feature = "minimal")))]
    #[tokio::test]
    async fn extract_natives_writes_benign_entries() {
        let dir = tempfile::tempdir().unwrap();
        let natives = dir.path().join("natives");
        let jar = zip_bytes(&[("liblwjgl.so", b"native-bytes")]);

        let (result, dest) = run_natives_extract(jar, &natives).await;

        result.unwrap();
        assert_eq!(
            std::fs::read(natives.join("liblwjgl.so")).unwrap(),
            b"native-bytes"
        );
        let _ = std::fs::remove_file(&dest);
    }
}
