//! Internal async I/O shim.
//!
//! The core pipeline is written against async filesystem/time primitives. Under the `tokio`
//! feature those are `tokio::fs` / `tokio::time`; without `tokio` (i.e. `blocking`-only, or a bare
//! engine with no transport feature) we swap in `std::fs` / `std::thread`, wrapped as
//! immediately-ready futures, so a plain `futures::executor::block_on` can drive the whole thing.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::error::MdtError;

/// Monotonic suffix for temporary sibling files, so concurrent writes never collide.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// A unique temporary sibling path next to `path` (same directory, same filesystem so rename is
/// atomic).
pub(crate) fn temp_sibling(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("mdt"));
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    name.push(format!(".mdt-tmp-{}-{seq}", std::process::id()));
    path.with_file_name(name)
}

/// Append `suffix` to the final path component without converting the path through a lossy string.
#[allow(dead_code)]
pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(feature = "tokio")]
async fn reject_unsafe_write_target(path: &Path) -> std::io::Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to write through a symbolic link",
        )),
        Ok(meta) if meta.is_dir() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination is a directory",
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(not(feature = "tokio"))]
fn reject_unsafe_write_target(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to write through a symbolic link",
        )),
        Ok(meta) if meta.is_dir() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination is a directory",
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(feature = "tokio")]
pub(crate) async fn read_to_string<P: AsRef<Path>>(path: P) -> std::io::Result<String> {
    tokio::fs::read_to_string(path).await
}

#[cfg(not(feature = "tokio"))]
pub(crate) async fn read_to_string<P: AsRef<Path>>(path: P) -> std::io::Result<String> {
    std::fs::read_to_string(path)
}

/// Atomically replace `path` with `contents` without ever writing through a symlink.
///
/// The payload goes to a fresh exclusive sibling first and is renamed into place only on success, so
/// an interrupted write can never leave a truncated version JSON or break a concurrent reader.
#[cfg(feature = "tokio")]
pub(crate) async fn write<P: AsRef<Path>, C: AsRef<[u8]>>(
    path: P,
    contents: C,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let path = path.as_ref();
    reject_unsafe_write_target(path).await?;
    let tmp = temp_sibling(path);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .await?;
    let result = async {
        file.write_all(contents.as_ref()).await?;
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&tmp, path).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// Atomically replace `path` with `contents` without ever writing through a symlink.
#[cfg(not(feature = "tokio"))]
pub(crate) async fn write<P: AsRef<Path>, C: AsRef<[u8]>>(
    path: P,
    contents: C,
) -> std::io::Result<()> {
    use std::io::Write;

    let path = path.as_ref();
    reject_unsafe_write_target(path)?;
    let tmp = temp_sibling(path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(contents.as_ref())?;
        file.flush()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(feature = "tokio")]
pub(crate) async fn create_dir_all<P: AsRef<Path>>(path: P) -> std::io::Result<()> {
    tokio::fs::create_dir_all(path).await
}

#[cfg(not(feature = "tokio"))]
pub(crate) async fn create_dir_all<P: AsRef<Path>>(path: P) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

#[cfg(feature = "tokio")]
pub(crate) async fn remove_file<P: AsRef<Path>>(path: P) -> std::io::Result<()> {
    tokio::fs::remove_file(path).await
}

#[cfg(not(feature = "tokio"))]
pub(crate) async fn remove_file<P: AsRef<Path>>(path: P) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

#[cfg(feature = "tokio")]
pub(crate) async fn remove_dir_all<P: AsRef<Path>>(path: P) -> std::io::Result<()> {
    tokio::fs::remove_dir_all(path).await
}

#[cfg(not(feature = "tokio"))]
pub(crate) async fn remove_dir_all<P: AsRef<Path>>(path: P) -> std::io::Result<()> {
    std::fs::remove_dir_all(path)
}

#[cfg(feature = "tokio")]
pub(crate) async fn rename<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> std::io::Result<()> {
    tokio::fs::rename(from, to).await
}

#[cfg(not(feature = "tokio"))]
pub(crate) async fn rename<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

#[cfg(all(feature = "tokio", not(feature = "minimal")))]
#[allow(dead_code)]
pub(crate) async fn copy<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> std::io::Result<u64> {
    tokio::fs::copy(from, to).await
}

#[cfg(all(not(feature = "tokio"), not(feature = "minimal")))]
#[allow(dead_code)]
pub(crate) async fn copy<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> std::io::Result<u64> {
    std::fs::copy(from, to)
}

/// Copy `from` into a **new** `to`, never opening an existing path — and therefore never writing
/// through a symlink planted at `to`.
///
/// `create_new` maps to `O_CREAT | O_EXCL` on Unix and `CREATE_NEW` on Windows; both fail
/// atomically when anything (including a symlink) already exists at the destination. That is why
/// this cannot be `fs::copy`, which truncates whatever the destination resolves to.
#[cfg(all(feature = "tokio", not(feature = "minimal")))]
pub(crate) async fn copy_create_new<P: AsRef<Path>, Q: AsRef<Path>>(
    from: P,
    to: Q,
) -> std::io::Result<u64> {
    let mut src = tokio::fs::File::open(from).await?;
    let mut dst = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)
        .await?;
    tokio::io::copy(&mut src, &mut dst).await
}

/// Copy `from` into a **new** `to`, never opening an existing path.
#[cfg(all(not(feature = "tokio"), not(feature = "minimal")))]
pub(crate) async fn copy_create_new<P: AsRef<Path>, Q: AsRef<Path>>(
    from: P,
    to: Q,
) -> std::io::Result<u64> {
    let mut src = std::fs::File::open(from)?;
    let mut dst = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    std::io::copy(&mut src, &mut dst)
}

/// Copy `from` over `to`, refusing to write through a symlink planted at `to`.
///
/// The destination is inspected without following links, removed only if it is a regular file (or
/// symlink-free existing entry), and recreated exclusively via [`copy_create_new`].
#[cfg(all(feature = "tokio", not(feature = "minimal")))]
pub(crate) async fn copy_replace_safe<P: AsRef<Path>, Q: AsRef<Path>>(
    from: P,
    to: Q,
) -> std::io::Result<u64> {
    let to = to.as_ref();
    match tokio::fs::symlink_metadata(to).await {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing to overwrite a symbolic link",
            ));
        }
        Ok(meta) if meta.is_dir() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "destination is a directory",
            ));
        }
        Ok(_) => tokio::fs::remove_file(to).await?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    copy_create_new(from, to).await
}

/// Copy `from` over `to`, refusing to write through a symlink planted at `to`.
#[cfg(all(not(feature = "tokio"), not(feature = "minimal")))]
pub(crate) async fn copy_replace_safe<P: AsRef<Path>, Q: AsRef<Path>>(
    from: P,
    to: Q,
) -> std::io::Result<u64> {
    let to = to.as_ref();
    match std::fs::symlink_metadata(to) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing to overwrite a symbolic link",
            ));
        }
        Ok(meta) if meta.is_dir() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "destination is a directory",
            ));
        }
        Ok(_) => std::fs::remove_file(to)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    copy_create_new(from, to).await
}

#[cfg(all(feature = "tokio", not(feature = "minimal")))]
pub(crate) async fn hard_link<P: AsRef<Path>, Q: AsRef<Path>>(
    from: P,
    to: Q,
) -> std::io::Result<()> {
    tokio::fs::hard_link(from, to).await
}

#[cfg(all(not(feature = "tokio"), not(feature = "minimal")))]
pub(crate) async fn hard_link<P: AsRef<Path>, Q: AsRef<Path>>(
    from: P,
    to: Q,
) -> std::io::Result<()> {
    std::fs::hard_link(from, to)
}

#[cfg(all(feature = "tokio", not(feature = "minimal")))]
pub(crate) async fn read_link<P: AsRef<Path>>(path: P) -> std::io::Result<std::path::PathBuf> {
    tokio::fs::read_link(path).await
}

#[cfg(all(not(feature = "tokio"), not(feature = "minimal")))]
pub(crate) async fn read_link<P: AsRef<Path>>(path: P) -> std::io::Result<std::path::PathBuf> {
    std::fs::read_link(path)
}

#[cfg(feature = "tokio")]
pub(crate) async fn metadata<P: AsRef<Path>>(path: P) -> std::io::Result<std::fs::Metadata> {
    tokio::fs::metadata(path).await
}

#[cfg(not(feature = "tokio"))]
pub(crate) async fn metadata<P: AsRef<Path>>(path: P) -> std::io::Result<std::fs::Metadata> {
    std::fs::metadata(path)
}

/// Metadata for `path` **without** following a final symlink.
///
/// `metadata` dereferences the link, so it cannot tell "a regular file" from "a symlink to a
/// regular file" — exactly the distinction a mount has to make before writing.
#[cfg(feature = "tokio")]
pub(crate) async fn symlink_metadata<P: AsRef<Path>>(
    path: P,
) -> std::io::Result<std::fs::Metadata> {
    tokio::fs::symlink_metadata(path).await
}

/// Metadata for `path` **without** following a final symlink.
#[cfg(not(feature = "tokio"))]
pub(crate) async fn symlink_metadata<P: AsRef<Path>>(
    path: P,
) -> std::io::Result<std::fs::Metadata> {
    std::fs::symlink_metadata(path)
}

#[cfg(feature = "tokio")]
pub(crate) async fn sleep(duration: Duration) {
    tokio::time::sleep(duration).await;
}

#[cfg(not(feature = "tokio"))]
pub(crate) async fn sleep(duration: Duration) {
    std::thread::sleep(duration);
}

/// Run `f` on the blocking pool (`tokio::task::spawn_blocking` normally, inline without `tokio`).
#[cfg(feature = "tokio")]
pub(crate) async fn spawn_blocking<F, R>(f: F) -> Result<R, MdtError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    tokio::task::spawn_blocking(f).await.map_err(MdtError::from)
}

#[cfg(not(feature = "tokio"))]
pub(crate) async fn spawn_blocking<F, R>(f: F) -> Result<R, MdtError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    Ok(f())
}

#[cfg(all(test, not(feature = "minimal")))]
mod tests {
    use super::*;

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn write_refuses_to_follow_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        let target = dir.path().join("config.json");
        std::fs::write(&victim, b"secret").unwrap();
        if !crate::test_support::try_symlink_file(&victim, &target) {
            return;
        }

        let err = write(&target, b"{\"id\":\"evil\"}").await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&victim).unwrap(), b"secret");
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn copy_replace_safe_refuses_destination_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.bin");
        let victim = dir.path().join("victim.txt");
        let dst = dir.path().join("dst.bin");
        std::fs::write(&src, b"payload").unwrap();
        std::fs::write(&victim, b"secret").unwrap();
        if !crate::test_support::try_symlink_file(&victim, &dst) {
            return;
        }

        let err = copy_replace_safe(&src, &dst).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&victim).unwrap(), b"secret");
    }
}
