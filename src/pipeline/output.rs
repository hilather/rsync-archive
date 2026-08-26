//! Output path helpers: overwrite checks, partial files, atomic rename.
//!
//! Temp naming: `{final}.partial.{pid}.{seq}` (unique per process and per create
//! within a process) so two concurrent runs never share a scratch file. Stale
//! partials from crashed runs are reclaimed by [`prepare_output`]: the legacy
//! `{final}.partial` name is always reclaimed; pid-suffixed names are reclaimed
//! only when the owning process is dead (Unix) or unconditionally (non-Unix).

use crate::error::{Error, Result};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Final and partial paths for an atomic archive write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputPaths {
    /// User-facing final path (`-o`).
    pub final_path: PathBuf,
    /// Process-unique scratch path: `{final}.partial.{pid}.{seq}`.
    pub partial_path: PathBuf,
}

static PARTIAL_SEQ: AtomicU64 = AtomicU64::new(0);

impl OutputPaths {
    /// Compute paths for `-o`.
    ///
    /// Naming: `{final}.partial.{pid}.{seq}` in the same directory. The unique
    /// suffix means a second concurrent `create`/`embed` at the same `-o`
    /// writes its own scratch file; the last successful commit wins and every
    /// committed archive is complete (never an interleaved mix).
    pub fn new(final_path: impl Into<PathBuf>) -> Self {
        let final_path = final_path.into();
        let partial_path = live_partial_path_for(&final_path);
        Self {
            final_path,
            partial_path,
        }
    }
}

/// Legacy/base partial name: `{path}.partial` (same directory).
///
/// This is the **prefix** of all live partial names
/// (`{final}.partial.{pid}.{seq}`) and the exact name written by versions
/// before per-process suffixes existed. Used for stale cleanup globbing and
/// for excluding in-progress outputs from selection.
pub fn partial_path_for(final_path: &Path) -> PathBuf {
    let mut os = final_path.as_os_str().to_owned();
    os.push(".partial");
    PathBuf::from(os)
}

/// Unique live partial name for this process: `{final}.partial.{pid}.{seq}`.
fn live_partial_path_for(final_path: &Path) -> PathBuf {
    let seq = PARTIAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut os = final_path.as_os_str().to_owned();
    os.push(format!(".partial.{}.{}", std::process::id(), seq));
    PathBuf::from(os)
}

/// Ensure we may write to `final_path`.
///
/// - If final exists and `force` is false → [`Error::OutputExists`].
/// - Stale partials (legacy `{final}.partial` and dead-process
///   `{final}.partial.*`) are removed. A live partial owned by a running
///   process is left alone — that other run commits or fails independently.
pub fn prepare_output(final_path: &Path, force: bool) -> Result<OutputPaths> {
    let paths = OutputPaths::new(final_path);
    if paths.final_path.exists() && !force {
        return Err(Error::OutputExists(paths.final_path.clone()));
    }
    cleanup_stale_partials(final_path, &paths.partial_path);
    if let Some(parent) = paths.final_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }
    Ok(paths)
}

/// Remove stale partials for `final_path`, never touching `keep` (our live one).
fn cleanup_stale_partials(final_path: &Path, keep: &Path) {
    // Legacy unsuffixed name (pre-pid-suffix versions; never live in current
    // versions, so always safe to reclaim).
    let legacy = partial_path_for(final_path);
    if legacy.exists() {
        let _ = fs::remove_file(&legacy);
    }

    let (Some(dir), Some(name)) = (final_path.parent(), final_path.file_name()) else {
        return;
    };
    let prefix = format!("{}.partial.", name.to_string_lossy());
    let Ok(rd) = fs::read_dir(if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    }) else {
        return;
    };
    for ent in rd.flatten() {
        let fname = ent.file_name();
        let Some(s) = fname.to_str() else { continue };
        let Some(rest) = s.strip_prefix(&prefix) else { continue };
        // `{pid}.{seq}` — skip removal when the owning process is alive.
        if let Some(pid_str) = rest.split('.').next() {
            if let Ok(pid) = pid_str.parse::<u32>() {
                if pid_is_alive(pid) {
                    continue;
                }
            }
        }
        let p = ent.path();
        if p != keep {
            let _ = fs::remove_file(p);
        }
    }
}

/// Whether `pid` is a running process (Unix; true elsewhere = keep).
#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    // kill(pid, 0): None = alive, EPERM = alive (owned by someone else).
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    matches!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM))
}

#[cfg(not(unix))]
fn pid_is_alive(_pid: u32) -> bool {
    false
}

/// Rename partial → final after successful finish.
///
/// The partial is `fsync`ed before the rename and the parent directory is
/// fsynced after (best-effort), so a committed archive is durable. On Unix the
/// rename atomically replaces an existing final; on Windows the final is
/// removed first (no atomic replace there).
pub fn commit_output(paths: &OutputPaths) -> Result<()> {
    fsync_file(&paths.partial_path)?;
    #[cfg(windows)]
    {
        if paths.final_path.exists() {
            fs::remove_file(&paths.final_path)?;
        }
    }
    fs::rename(&paths.partial_path, &paths.final_path)?;
    fsync_parent_dir(&paths.final_path);
    Ok(())
}

/// Flush a finished file's data+metadata to stable storage.
fn fsync_file(path: &Path) -> Result<()> {
    let f = fs::File::open(path)
        .map_err(|e| Error::Archive(format!("open {} for fsync: {e}", path.display())))?;
    f.sync_all()
        .map_err(|e| Error::Archive(format!("fsync {}: {e}", path.display())))
}

/// Best-effort directory fsync so the rename itself is durable (Unix only).
#[cfg(unix)]
fn fsync_parent_dir(final_path: &Path) {
    if let Some(parent) = final_path.parent() {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
}

#[cfg(not(unix))]
fn fsync_parent_dir(_final_path: &Path) {}

/// Verify the finished partial, then commit. On verification failure the
/// partial is removed and an existing final file is left untouched.
pub fn verify_and_commit(paths: &OutputPaths, verify: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    if let Err(e) = verify(&paths.partial_path) {
        cleanup_partial(paths);
        return Err(e);
    }
    commit_output(paths)
}

/// Best-effort cleanup of this run's partial on failure (does not error if
/// missing). Never touches other processes' partials.
pub fn cleanup_partial(paths: &OutputPaths) {
    let _ = fs::remove_file(&paths.partial_path);
}

/// Check whether the final output path already exists.
pub fn output_exists(final_path: &Path) -> bool {
    final_path.exists()
}

/// Lexical absolute path: join with CWD if needed, then resolve `.` / `..`
/// components without touching the filesystem (symlinks not followed).
fn absolutize_lexical(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Filter that excludes the create/embed output (and its in-progress
/// partials) from selection, so the tool never archives its own output —
/// regardless of whether the output sits under a SRC tree or CWD.
///
/// Matching is lexical (no per-entry syscalls): same directory as `-o` and
/// either the exact final name or a `{name}.partial` / `{name}.partial.*`
/// temp name.
#[derive(Debug, Clone)]
pub struct OutputArtifactFilter {
    dir: PathBuf,
    name: std::ffi::OsString,
    partial_prefix: std::ffi::OsString,
}

impl OutputArtifactFilter {
    pub fn new(output: &Path) -> Self {
        let abs = absolutize_lexical(output);
        let name = abs
            .file_name()
            .map(|n| n.to_owned())
            .unwrap_or_default();
        let mut partial_prefix = name.clone();
        partial_prefix.push(".partial");
        let dir = abs
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            dir,
            name,
            partial_prefix,
        }
    }

    /// True when `candidate` is the final output or one of its partial temps.
    pub fn is_artifact(&self, candidate: &Path) -> bool {
        if self.name.is_empty() {
            return false;
        }
        let cabs = absolutize_lexical(candidate);
        if cabs.parent() != Some(self.dir.as_path()) {
            return false;
        }
        let Some(cname) = cabs.file_name() else { return false };
        if cname == self.name {
            return true;
        }
        // `{name}.partial` (legacy) or `{name}.partial.{…}` (live/stale).
        let cname = cname.to_string_lossy();
        let prefix = self.partial_prefix.to_string_lossy();
        cname == prefix || cname.starts_with(&format!("{prefix}."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn partial_naming_unique_and_prefixed() {
        let base = partial_path_for(Path::new("out.7z"));
        assert_eq!(base, PathBuf::from("out.7z.partial"));
        let a = OutputPaths::new("out.7z");
        let b = OutputPaths::new("out.7z");
        assert_ne!(a.partial_path, b.partial_path, "partials must be unique");
        let s = a.partial_path.to_string_lossy().into_owned();
        assert!(s.starts_with("out.7z.partial."), "{s}");
    }

    #[test]
    fn prepare_errors_if_exists_without_force() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out.7z");
        fs::write(&out, b"x").unwrap();
        let err = prepare_output(&out, false).unwrap_err();
        assert!(matches!(err, Error::OutputExists(_)));
    }

    #[test]
    fn prepare_force_allows_existing_and_clears_stale_partial() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out.7z");
        fs::write(&out, b"old").unwrap();
        fs::write(partial_path_for(&out), b"stale-legacy").unwrap();
        // Well above any realistic pid_max → kill(pid, 0) reports dead.
        fs::write(dir.path().join("out.7z.partial.99999999.9"), b"stale-pid").unwrap();
        let paths = prepare_output(&out, true).unwrap();
        assert_eq!(paths.final_path, out);
        assert!(!partial_path_for(&out).exists());
        assert!(!dir.path().join("out.7z.partial.99999999.9").exists());
    }

    #[test]
    fn prepare_keeps_live_process_partial() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out.7z");
        let live = dir
            .path()
            .join(format!("out.7z.partial.{}.7", std::process::id()));
        fs::write(&live, b"other run in progress").unwrap();
        let _paths = prepare_output(&out, false).unwrap();
        assert!(live.exists(), "live partial of running pid must survive");
    }

    #[test]
    fn commit_renames_partial_to_final_over_existing() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out.7z");
        fs::write(&out, b"old-good").unwrap();
        let paths = prepare_output(&out, true).unwrap();
        fs::write(&paths.partial_path, b"archive-bytes").unwrap();
        commit_output(&paths).unwrap();
        assert!(paths.final_path.exists());
        assert!(!paths.partial_path.exists());
        assert_eq!(fs::read(&paths.final_path).unwrap(), b"archive-bytes");
    }

    #[test]
    fn verify_and_commit_failure_preserves_final_and_drops_partial() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out.7z");
        fs::write(&out, b"old-good").unwrap();
        let paths = prepare_output(&out, true).unwrap();
        fs::write(&paths.partial_path, b"suspect").unwrap();
        let err = verify_and_commit(&paths, |_| {
            Err(Error::Archive("simulated verify failure".into()))
        })
        .unwrap_err();
        assert!(matches!(err, Error::Archive(_)), "{err:?}");
        assert_eq!(
            fs::read(&out).unwrap(),
            b"old-good",
            "failed verify must leave the previous final intact"
        );
        assert!(!paths.partial_path.exists(), "partial cleaned on verify failure");
    }

    #[test]
    fn verify_and_commit_success_commits() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out.7z");
        let paths = prepare_output(&out, false).unwrap();
        fs::write(&paths.partial_path, b"new-bytes").unwrap();
        verify_and_commit(&paths, |_| Ok(())).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"new-bytes");
        assert!(!paths.partial_path.exists());
    }

    #[test]
    fn cleanup_partial_idempotent() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("x.7z");
        let paths = OutputPaths::new(&out);
        fs::write(&paths.partial_path, b"x").unwrap();
        cleanup_partial(&paths);
        assert!(!paths.partial_path.exists());
        cleanup_partial(&paths); // no error
    }

    #[test]
    fn output_exists_helper() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("x.7z");
        assert!(!output_exists(&out));
        fs::write(&out, b"1").unwrap();
        assert!(output_exists(&out));
    }

    #[test]
    fn artifact_filter_matches_final_and_partials() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out.7z");
        let f = OutputArtifactFilter::new(&out);
        assert!(f.is_artifact(&out));
        assert!(f.is_artifact(&dir.path().join("out.7z.partial")));
        assert!(f.is_artifact(&dir.path().join("out.7z.partial.123.0")));
        assert!(!f.is_artifact(&dir.path().join("out.7z.partialbak")));
        assert!(!f.is_artifact(&dir.path().join("other.7z")));
        assert!(!f.is_artifact(&dir.path().join("sub").join("out.7z")));
        // Relative candidate with ./ and .. noise
        let cwd = std::env::current_dir().unwrap();
        let rel = PathBuf::from("./x/../x.txt");
        let f2 = OutputArtifactFilter::new(&cwd.join("x.txt"));
        assert!(f2.is_artifact(&rel));
    }
}
