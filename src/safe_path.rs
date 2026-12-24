//! Path validation for untrusted archives (Zip Slip defence).
//!
//! A JAR is third-party input: its entry names are attacker-controlled and may try to name
//! `/bin/sh`, `../../home/alice/.bashrc`, `C:\Windows\System32\drivers\etc\hosts`, `options.txt:hidden`
//! (an NTFS alternate data stream) or `CON` (a Windows device). Every extractor in MDT funnels a
//! name through [`validate_extract_path`], and [`reject_symlink_destination`] blocks the second
//! half of the same attack — writing *through* a symlink already planted at the destination.
//!
//! The checks are lexical (no filesystem access), so they work for paths that do not exist yet and
//! cannot be defeated by a TOCTOU race: a name is either rejected outright or provably stays under
//! the extraction root.

#![cfg_attr(feature = "minimal", allow(dead_code))]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::error::MdtError;

/// Upper bound on the number of entries a single archive may contain.
pub(crate) const MAX_ARCHIVE_ENTRIES: usize = 100_000;
/// Upper bound on the decompressed size of a single archive entry (512 MiB).
pub(crate) const MAX_ARCHIVE_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
/// Upper bound on the total decompressed size of one archive (2 GiB).
pub(crate) const MAX_ARCHIVE_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Whether `component` names a Windows device, which must never be opened by path.
///
/// `File::create("CON")` does not create a file on Windows — it opens the console device. A jar
/// entry of `con` (or `CON.txt`, `NUL`, `COM1`, ...) would therefore write to a device instead of
/// the extraction directory.
pub(crate) fn is_windows_device_name(component: &str) -> bool {
    // Windows silently strips trailing spaces/dots, so `CON .txt` and `NUL.` still name devices.
    let trimmed = component.trim_end_matches([' ', '.']);
    // `CON.txt` still refers to the device, so only the stem matters (and Windows ignores trailing
    // spaces before the extension too).
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches(' ');
    if ["CON", "PRN", "AUX", "NUL", "CLOCK$"]
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
    {
        return true;
    }
    // `COM1`..`COM9`, `LPT1`..`LPT9` (COM0/LPT0 are ordinary file names).
    let bytes = stem.as_bytes();
    bytes.len() == 4
        && (bytes[..3].eq_ignore_ascii_case(b"COM") || bytes[..3].eq_ignore_ascii_case(b"LPT"))
        && bytes[3].is_ascii_digit()
        && bytes[3] != b'0'
}

/// Validate an archive entry name against the directory it would be extracted into.
///
/// Returns the destination path when the entry provably stays inside `base`, or
/// [`MdtError::UnsafeArchivePath`] naming the raw entry and the reason it was rejected.
///
/// Callers must **abort the whole extraction** on `Err`: skipping a hostile entry leaves a
/// half-extracted, unverified tree behind, which is worse than failing loudly.
///
/// # Errors
///
/// [`MdtError::UnsafeArchivePath`] for an empty name, a NUL byte, a `:`, a leading separator, any
/// `..` component, a Windows device name (on Windows only), or a joined path outside `base`.
pub(crate) fn validate_extract_path(base: &Path, entry_name: &str) -> Result<PathBuf, MdtError> {
    let reject = |reason: &'static str| MdtError::UnsafeArchivePath {
        entry: entry_name.to_string(),
        reason,
    };

    if entry_name.is_empty() {
        return Err(reject("empty entry name"));
    }
    // A NUL byte ends the name at the syscall boundary, so the checked and the opened path would
    // differ.
    if entry_name.contains('\0') {
        return Err(reject("NUL byte in entry name"));
    }
    // Control characters (newlines, ESC/ANSI sequences, ...) have no place in a archive entry name
    // and would otherwise reach logs and terminal output verbatim.
    if entry_name.chars().any(char::is_control) {
        return Err(reject("control character in entry name"));
    }
    // `:` covers both a Windows drive prefix (`C:\...`, `C:relative`) and an NTFS alternate data
    // stream (`options.txt:hidden`). It is a legal filename character on Unix, but rejecting it
    // everywhere keeps a tree validated on one OS from turning dangerous when it is consumed on
    // another.
    if entry_name.contains(':') {
        return Err(reject("`:` (drive prefix or alternate data stream)"));
    }
    // Absolute in both dialects: `/etc/passwd`, `\Windows\...`, `\\server\share`, `\\?\C:\...`.
    if entry_name.starts_with('/') || entry_name.starts_with('\\') {
        return Err(reject("absolute path"));
    }

    // Split on both separators: a `..` hides behind either one, and archives are routinely built
    // on a different OS than the one that extracts them.
    let components: Vec<&str> = entry_name.split(['/', '\\']).collect();
    if components.contains(&"..") {
        return Err(reject("parent-directory (`..`) component"));
    }
    if cfg!(windows)
        && components.iter().any(|component| {
            is_windows_device_name(component)
                || (*component != "." && (component.ends_with('.') || component.ends_with(' ')))
        })
    {
        return Err(reject("Windows device name or trailing dot/space"));
    }

    let full_path = base.join(entry_name);
    // Defence in depth: for a well-formed name the checks above already guarantee this, but a
    // future change to the join rules must never silently hand back a path outside `base`.
    if !full_path.starts_with(base) {
        return Err(reject("escapes the extraction root"));
    }
    Ok(full_path)
}

/// Refuse to write `path` when something already exists there as a symbolic link.
///
/// `std::fs::File::create` follows links, so a symlink planted at the destination makes the
/// extraction overwrite whatever it points at (`/etc/passwd`, a launcher's account store,
/// `C:\Windows\System32\config\SAM`). Extractors call this immediately before creating the file.
///
/// # Errors
///
/// [`MdtError::UnsafeArchivePath`] if `path` exists and is a symlink. A missing path, or any
/// non-link (regular file, directory), is allowed — overwriting a stale regular file is the
/// normal re-extraction case.
#[allow(dead_code)]
pub(crate) fn reject_symlink_destination(path: &Path) -> Result<(), MdtError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(MdtError::UnsafeArchivePath {
            entry: path.display().to_string(),
            reason: "destination is a symbolic link",
        }),
        _ => Ok(()),
    }
}

/// Whether `path` is a symbolic link (without following it).
#[must_use]
pub(crate) fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// Reject a symlink planted as an intermediate directory between `base` and `path`.
///
/// [`create_extract_file`] guards the final component; this closes the other half of the attack,
/// where an archive entry `sub/file` is written through a pre-existing `base/sub` link that points
/// at a directory outside the extraction root. Components that do not exist yet are fine (they will
/// be created as real directories).
///
/// # Errors
///
/// [`MdtError::UnsafeArchivePath`] when an existing ancestor below `base` is a symbolic link.
pub(crate) fn reject_symlink_ancestors(base: &Path, path: &Path) -> Result<(), MdtError> {
    let Ok(relative) = path.strip_prefix(base) else {
        return Err(MdtError::UnsafeArchivePath {
            entry: path.display().to_string(),
            reason: "path is outside the extraction root",
        });
    };
    let mut current = base.to_path_buf();
    let Some(parent) = relative.parent() else {
        return Ok(());
    };
    for component in parent.components() {
        current.push(component.as_os_str());
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(MdtError::UnsafeArchivePath {
                    entry: current.display().to_string(),
                    reason: "parent directory is a symbolic link",
                });
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(MdtError::UnsafeArchivePath {
                    entry: current.display().to_string(),
                    reason: "parent path is not a directory",
                });
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Open `out_path` for writing a freshly extracted archive entry without following symlinks.
///
/// A stale regular file is removed first, then the file is created with `create_new` (`O_EXCL` /
/// `CREATE_NEW`), which fails atomically if anything — including a link planted in the race window —
/// appeared at the path.
///
/// # Errors
///
/// [`MdtError::UnsafeArchivePath`] when the destination is (or became) a symlink, or any I/O error.
pub(crate) fn create_extract_file(out_path: &Path) -> Result<std::fs::File, MdtError> {
    let reject = |reason: &'static str| MdtError::UnsafeArchivePath {
        entry: out_path.display().to_string(),
        reason,
    };
    match std::fs::symlink_metadata(out_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(reject("destination is a symbolic link"));
        }
        Ok(meta) if meta.is_dir() => {
            return Err(reject("destination is a directory"));
        }
        Ok(_) => std::fs::remove_file(out_path)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out_path)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                reject("destination appeared during extraction")
            } else {
                MdtError::IoError(e)
            }
        })
}

/// Copy at most a bounded amount of decompressed archive data into `out`.
///
/// `remaining_total` is decremented as bytes are written, enforcing both the per-entry and the
/// whole-archive limits against zip bombs whose declared sizes may lie.
///
/// # Errors
///
/// [`MdtError::UnsafeArchivePath`] when the entry or archive exceeds the configured limits.
pub(crate) fn copy_entry_limited<R: Read, W: Write>(
    entry: &mut R,
    out: &mut W,
    entry_name: &str,
    remaining_total: &mut u64,
) -> Result<u64, MdtError> {
    let limit = MAX_ARCHIVE_ENTRY_BYTES.min(*remaining_total);
    let mut limited = entry.take(limit.saturating_add(1));
    let written = std::io::copy(&mut limited, out)?;
    if written > MAX_ARCHIVE_ENTRY_BYTES {
        return Err(MdtError::UnsafeArchivePath {
            entry: entry_name.to_string(),
            reason: "archive entry exceeds the per-entry extraction size limit",
        });
    }
    if written > *remaining_total {
        return Err(MdtError::UnsafeArchivePath {
            entry: entry_name.to_string(),
            reason: "archive exceeds the total extraction size limit",
        });
    }
    *remaining_total -= written;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> PathBuf {
        PathBuf::from("root").join("unpack")
    }

    #[test]
    fn accepts_plain_relative_entries() {
        for entry in [
            "a.txt",
            "assets/minecraft/textures/block/stone.png",
            "natives/libjl_awt.so",
            "./nested/dir/file.bin",
            "dir.with.dots/file.jar",
        ] {
            let path =
                validate_extract_path(&base(), entry).unwrap_or_else(|e| panic!("{entry}: {e}"));
            assert_eq!(path, base().join(entry), "{entry}");
            assert!(path.starts_with(base()), "{entry}");
        }
    }

    #[test]
    fn rejects_parent_directory_entries() {
        for entry in [
            "../escape.txt",
            "../../../../etc/passwd",
            "a/../../escape.txt",
            "a/b/../c.txt",
            "..\\escape.txt",
            "a\\..\\..\\escape.txt",
            "..",
            "a/..",
        ] {
            let err = validate_extract_path(&base(), entry).expect_err(entry);
            assert!(
                matches!(err, MdtError::UnsafeArchivePath { .. }),
                "{entry} produced {err:?}"
            );
        }
    }

    #[test]
    fn rejects_absolute_entries() {
        for entry in [
            "/etc/passwd",
            "\\Windows\\System32\\drivers\\etc\\hosts",
            "\\\\attacker\\share\\payload.dll",
            "//server/share/payload.dll",
        ] {
            let err = validate_extract_path(&base(), entry).expect_err(entry);
            assert!(
                matches!(err, MdtError::UnsafeArchivePath { .. }),
                "{entry} produced {err:?}"
            );
        }
    }

    #[test]
    fn rejects_windows_drive_prefixes_and_alternate_data_streams() {
        for entry in [
            "C:/Windows/System32/drivers/etc/hosts",
            "C:\\Windows\\win.ini",
            "c:relative.txt",
            "file.txt:hidden",
            "assets/a.txt::$DATA",
        ] {
            let err = validate_extract_path(&base(), entry).expect_err(entry);
            assert!(
                matches!(err, MdtError::UnsafeArchivePath { .. }),
                "{entry} produced {err:?}"
            );
        }
    }

    #[test]
    fn rejects_control_characters_in_entry_names() {
        for entry in ["evil\n.txt", "esc\u{1b}[31m.txt", "tab\tname"] {
            let err = validate_extract_path(&base(), entry).expect_err(entry);
            assert!(
                matches!(err, MdtError::UnsafeArchivePath { .. }),
                "{entry:?} produced {err:?}"
            );
        }
    }

    #[test]
    fn rejects_nul_bytes_and_empty_names() {
        for entry in ["", "evil\0.txt", "a/\0b"] {
            let err = validate_extract_path(&base(), entry).expect_err("must be rejected");
            assert!(
                matches!(err, MdtError::UnsafeArchivePath { .. }),
                "{entry:?} produced {err:?}"
            );
        }
    }

    #[test]
    fn rejects_windows_device_names_only_on_windows() {
        for entry in [
            "CON",
            "con.txt",
            "NUL",
            "COM1",
            "lpt9.sys",
            "dir/AUX/file.bin",
        ] {
            let result = validate_extract_path(&base(), entry);
            if cfg!(windows) {
                let err = result.expect_err(entry);
                assert!(
                    matches!(err, MdtError::UnsafeArchivePath { .. }),
                    "{entry} produced {err:?}"
                );
            } else {
                // `con.txt` is an ordinary file name on Unix; rejecting it would break extraction
                // of legitimate archives there.
                assert!(
                    result.is_ok(),
                    "{entry} should be allowed on Unix: {result:?}"
                );
            }
        }
        // `COM0` / `LPT0` are ordinary names on Windows too.
        assert!(validate_extract_path(&base(), "COM0").is_ok());
    }

    #[test]
    fn rejected_entries_report_their_own_name() {
        // The error must carry the raw entry (so a launcher can log/blocklist it) and never a
        // silently rewritten path.
        let err = validate_extract_path(&base(), "../etc/passwd").unwrap_err();
        match err {
            MdtError::UnsafeArchivePath { entry, reason } => {
                assert_eq!(entry, "../etc/passwd");
                assert!(!reason.is_empty());
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[cfg(not(feature = "minimal"))]
    #[test]
    fn reject_symlink_destination_flags_a_planted_link() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"secret").unwrap();
        let link = dir.path().join("entry.txt");

        // Writing to a missing path is fine.
        assert!(reject_symlink_destination(&link).is_ok());

        // A regular file is fine (normal re-extraction).
        std::fs::write(&link, b"stale").unwrap();
        assert!(reject_symlink_destination(&link).is_ok());

        std::fs::remove_file(&link).unwrap();
        if !crate::test_support::try_symlink_file(&victim, &link) {
            // Windows without Developer Mode / admin rights cannot create symlinks; skip.
            return;
        }

        let err = reject_symlink_destination(&link).expect_err("symlink must be rejected");
        assert!(
            matches!(err, MdtError::UnsafeArchivePath { .. }),
            "unexpected error: {err:?}"
        );
        // The victim link target was not touched.
        assert_eq!(std::fs::read(&victim).unwrap(), b"secret");
    }

    #[test]
    fn copy_entry_limited_enforces_total_budget() {
        let entry = b"abcdefgh";
        let mut out = Vec::new();
        let mut remaining = 4u64;
        let err = copy_entry_limited(&mut &entry[..], &mut out, "x.bin", &mut remaining)
            .expect_err("oversized entry must be rejected");
        assert!(matches!(err, MdtError::UnsafeArchivePath { .. }));

        let mut out = Vec::new();
        let mut remaining = 8u64;
        copy_entry_limited(&mut &entry[..], &mut out, "x.bin", &mut remaining).unwrap();
        assert_eq!(out, entry);
        assert_eq!(remaining, 0);
    }

    #[cfg(not(feature = "minimal"))]
    #[test]
    fn create_extract_file_refuses_symlink_destination_and_replaces_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"secret").unwrap();
        let link = dir.path().join("entry.txt");
        if crate::test_support::try_symlink_file(&victim, &link) {
            let err = create_extract_file(&link).expect_err("symlink must be rejected");
            assert!(matches!(err, MdtError::UnsafeArchivePath { .. }));
            assert_eq!(std::fs::read(&victim).unwrap(), b"secret");
        }

        let regular = dir.path().join("regular.txt");
        std::fs::write(&regular, b"stale").unwrap();
        create_extract_file(&regular).unwrap();
        assert_eq!(std::fs::read(&regular).unwrap(), b"");
    }

    #[cfg(not(feature = "minimal"))]
    #[test]
    fn reject_symlink_ancestors_blocks_directory_link_escape() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("extract");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        if !crate::test_support::try_symlink_dir(&outside, &root.join("sub")) {
            return;
        }
        let target = validate_extract_path(&root, "sub/evil.txt").unwrap();
        let err = reject_symlink_ancestors(&root, &target).expect_err("symlink ancestor must fail");
        assert!(matches!(err, MdtError::UnsafeArchivePath { .. }));
    }
}
