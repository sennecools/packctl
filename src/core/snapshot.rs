//! Rollback snapshots.
//!
//! A snapshot is a rollback point created before mutating managed server
//! files. Snapshots preserve updater-managed state only; they deliberately do
//! not duplicate large persistent runtime data such as `world/` (see design notes
//! "Snapshot" and "Rollback").
//!
//! Layout:
//! ```text
//! <server_root>/.packctl/snapshots/<timestamp>/
//! ├── manifest.json
//! └── files/<relative path of each snapshotted file>
//! ```
//!

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::core::state::ManagedFile;
use crate::error::{PackError, Result};
use crate::fs::copy::{copy_file, remove_file};
use crate::fs::hashing::sha256_file;
use crate::fs::paths::{safe_join, strip_server_root};

/// Directory name timestamp format, e.g. `2026-08-14T22-41-10Z`.
const SNAPSHOT_STAMP_FORMAT: &str = "%Y-%m-%dT%H-%M-%SZ";

/// What a snapshot captured.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub created: DateTime<Utc>,
    /// Relative path (forward slashes) -> info for each snapshotted file.
    pub files: HashMap<String, ManagedFile>,
    /// Every relative path the update planned to touch
    /// (add/modify/remove/overlay).
    pub tracked_paths: Vec<String>,
    /// True for a snapshot taken before a state refresh: a commit that kept
    /// the recorded version and changed only the bookkeeping in `state.json`
    /// (for example re-recording a state file written by an older packctl).
    /// `rollback` passes over these, because restoring one would undo nothing
    /// the user can see. A commit that records a different version is a
    /// normal rollback point even when it changed no server files. Absent in
    /// manifests written before the field existed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub state_refresh: bool,
    /// When `packctl rollback` restored this snapshot. A restored snapshot
    /// is never restored again, and snapshots taken between its creation
    /// and its restore describe an undone change, so rollback passes over
    /// them too and the next rollback goes one step further back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored: Option<DateTime<Utc>>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// A rollback point on disk.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// Absolute path of the snapshot directory.
    pub dir: PathBuf,
    pub created: DateTime<Utc>,
    /// In-memory copy of `dir/manifest.json`.
    pub manifest: SnapshotManifest,
}

impl Snapshot {
    /// Path of the snapshot's `manifest.json`.
    pub fn manifest_path(&self) -> PathBuf {
        self.dir.join("manifest.json")
    }

    /// Directory holding the copied managed files.
    pub fn files_root(&self) -> PathBuf {
        self.dir.join("files")
    }
}

/// Creates a snapshot of `files` before mutating them.
///
/// `files` are absolute paths to existing managed/overlay files that will be
/// touched; each is copied into the snapshot's `files/` subdir preserving its
/// relative path under `server_root`, and hashed for the manifest. Files that
/// do not exist (NotFound) or are not regular files are skipped. `tracked_paths`
/// records every relative path the update planned to touch.
pub fn create_snapshot(
    server_root: &Path,
    files: &[&Path],
    tracked_paths: &[&str],
) -> Result<Snapshot> {
    create_snapshot_with(server_root, files, tracked_paths, false)
}

/// Creates a snapshot before a state refresh, a commit that keeps the
/// recorded version and changes only `state.json`.
///
/// It works like [`create_snapshot`] but marks the manifest `state_refresh`,
/// so [`rollback_target`] does not let it hide the last real change.
pub fn create_state_refresh_snapshot(
    server_root: &Path,
    files: &[&Path],
    tracked_paths: &[&str],
) -> Result<Snapshot> {
    create_snapshot_with(server_root, files, tracked_paths, true)
}

fn create_snapshot_with(
    server_root: &Path,
    files: &[&Path],
    tracked_paths: &[&str],
    state_refresh: bool,
) -> Result<Snapshot> {
    let created = Utc::now();
    let snapshots_root = server_root.join(".packctl").join("snapshots");
    let dir = create_unique_snapshot_dir(&snapshots_root, created)?;
    std::fs::create_dir(dir.join("files")).map_err(|e| {
        PackError::io(
            format!("create snapshot files directory '{}'", dir.display()),
            e,
        )
    })?;

    // Validate every source before creating partial snapshot contents.
    for file in files {
        let rel = strip_server_root(server_root, file)?;
        reject_symlink_components(server_root, &server_root.join(rel))?;
    }

    let mut manifest_files = HashMap::new();
    for file in files {
        let rel = strip_server_root(server_root, file)?;
        let metadata = match std::fs::metadata(file) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(PackError::io(
                    format!("stat '{}' while creating snapshot", file.display()),
                    e,
                ));
            }
        };
        if !metadata.is_file() {
            continue;
        }
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let dest = dir.join("files").join(&rel);
        copy_file(file, &dest)?;
        let sha256 = sha256_file(file)?;
        manifest_files.insert(rel_str, ManagedFile::new(sha256, metadata.len()));
    }

    let manifest = SnapshotManifest {
        created,
        files: manifest_files,
        tracked_paths: tracked_paths.iter().map(|s| s.to_string()).collect(),
        state_refresh,
        restored: None,
    };
    write_manifest(&dir, &manifest)?;

    Ok(Snapshot {
        dir,
        created,
        manifest,
    })
}

/// Restores the server to the state captured by `snapshot`.
///
/// The manifest is always loaded from `snapshot.dir/manifest.json` so a
/// snapshot can be restored even when only its directory is known.
///
/// 1. Every `tracked_path` not present in the manifest's `files` is removed
///    from `server_root` if it exists (these were files a failed update added).
/// 2. Every snapshotted file is copied back over `<server_root>/<rel>`,
///    recreating parent directories. A failed restore copy surfaces a clear
///    contextual error rather than leaving the server half-restored silently.
///
/// Persistent runtime data (`world/`, `logs/`, ...) is never touched; callers
/// only pass managed paths as `tracked_paths` and `files`.
pub fn restore_snapshot(server_root: &Path, snapshot: &Snapshot) -> Result<()> {
    let manifest = load_manifest(&snapshot.dir)?;
    let files_root = snapshot.dir.join("files");

    // Check all restore sources and destinations before deleting newly-added files.
    for tracked in &manifest.tracked_paths {
        let target = safe_join(server_root, Path::new(tracked))?;
        reject_symlink_components(server_root, &target)?;
    }
    for rel in manifest.files.keys() {
        let source = files_root.join(rel_path_from_string(rel));
        if !source.is_file() {
            return Err(PackError::State(format!(
                "snapshot '{}' is missing restore file '{}'",
                snapshot.dir.display(),
                rel
            )));
        }
        reject_symlink_components(&files_root, &source)?;
        let target = safe_join(server_root, Path::new(rel))?;
        reject_symlink_components(server_root, &target)?;
    }

    for tracked in &manifest.tracked_paths {
        if !manifest.files.contains_key(tracked) {
            let target = safe_join(server_root, Path::new(tracked))?;
            remove_file(&target)?;
        }
    }

    for rel in manifest.files.keys() {
        let source = files_root.join(rel_path_from_string(rel));
        let target = safe_join(server_root, Path::new(rel))?;
        copy_file(&source, &target)?;
    }
    Ok(())
}

/// Lists snapshots newest-first.
///
/// Missing snapshots directory yields an empty list. A snapshot whose
/// `manifest.json` is unreadable or corrupt is surfaced as an error so that
/// corruption is visible rather than silently skipped.
pub fn list_snapshots(server_root: &Path) -> Result<Vec<Snapshot>> {
    let snapshots_root = server_root.join(".packctl").join("snapshots");
    let entries = match std::fs::read_dir(&snapshots_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(PackError::io(
                format!("list snapshots in '{}'", snapshots_root.display()),
                e,
            ));
        }
    };

    let mut snapshots = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            PackError::io(
                format!("read snapshot directory '{}'", snapshots_root.display()),
                e,
            )
        })?;
        let file_type = entry.file_type().map_err(|e| {
            PackError::io(
                format!("stat snapshot entry '{}'", entry.path().display()),
                e,
            )
        })?;
        if !file_type.is_dir() {
            continue;
        }
        let dir = entry.path();
        let manifest = load_manifest(&dir)?;
        snapshots.push(Snapshot {
            dir,
            created: manifest.created,
            manifest,
        });
    }

    snapshots.sort_by(|a, b| {
        b.created
            .cmp(&a.created)
            .then_with(|| b.dir.file_name().cmp(&a.dir.file_name()))
    });
    Ok(snapshots)
}

/// Removes the oldest snapshots so that at most `keep` (at least one)
/// remain, and returns the removed directories, oldest last.
///
/// Snapshots are ordered as [`list_snapshots`] orders them, so the newest
/// `keep` rollback points always survive.
pub fn prune_snapshots(server_root: &Path, keep: usize) -> Result<Vec<PathBuf>> {
    let snapshots = list_snapshots(server_root)?;
    let mut removed = Vec::new();
    for snapshot in snapshots.iter().skip(keep.max(1)) {
        crate::fs::copy::remove_tree(&snapshot.dir)?;
        removed.push(snapshot.dir.clone());
    }
    Ok(removed)
}

/// The snapshot `packctl rollback` restores, from a newest-first list.
///
/// This is the newest snapshot, so rollback undoes the last packctl change:
/// a file update, or a commit that recorded a new version without file
/// changes (restoring that one reverts only the record). State-refresh
/// snapshots (see [`create_state_refresh_snapshot`]) kept the recorded
/// version, so they are passed over in favor of the newest real change.
/// When every snapshot is a state refresh, the newest one is restored.
///
/// Snapshots that were already restored are never chosen again, and neither
/// are snapshots taken after a restored snapshot but before that rollback
/// ran: they belong to the change the rollback undid. So a second rollback
/// goes one step further back instead of replaying the first one.
/// Returns the chosen snapshot and how many newer state-refresh snapshots
/// were passed over.
pub fn rollback_target(snapshots: &[Snapshot]) -> Option<(&Snapshot, usize)> {
    let undone = |snapshot: &Snapshot| {
        snapshot.manifest.restored.is_some()
            || snapshots.iter().any(|other| {
                other.manifest.restored.is_some_and(|restored| {
                    other.created <= snapshot.created && snapshot.created < restored
                })
            })
    };
    let candidates: Vec<&Snapshot> = snapshots.iter().filter(|s| !undone(s)).collect();
    match candidates
        .iter()
        .position(|snapshot| !snapshot.manifest.state_refresh)
    {
        Some(index) => Some((candidates[index], index)),
        None => candidates.first().map(|snapshot| (*snapshot, 0)),
    }
}

/// Records on disk that `snapshot` was restored (see
/// [`SnapshotManifest::restored`]).
pub fn mark_restored(snapshot: &Snapshot) -> Result<()> {
    let mut manifest = load_manifest(&snapshot.dir)?;
    manifest.restored = Some(Utc::now());
    write_manifest(&snapshot.dir, &manifest)
}

/// Reads and parses `dir/manifest.json`.
fn load_manifest(dir: &Path) -> Result<SnapshotManifest> {
    let path = dir.join("manifest.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(PackError::NotFound(format!(
                "snapshot manifest not found: '{}'",
                path.display()
            )));
        }
        Err(e) => {
            return Err(PackError::io(
                format!("read snapshot manifest '{}'", path.display()),
                e,
            ));
        }
    };
    serde_json::from_slice(&bytes).map_err(|e| {
        PackError::State(format!(
            "failed to parse snapshot manifest '{}': {e}",
            path.display()
        ))
    })
}

/// Writes `manifest` as `dir/manifest.json`.
fn write_manifest(dir: &Path, manifest: &SnapshotManifest) -> Result<()> {
    let path = dir.join("manifest.json");
    let json = serde_json::to_vec_pretty(manifest).map_err(|e| {
        PackError::State(format!(
            "failed to serialize snapshot manifest '{}': {e}",
            path.display()
        ))
    })?;
    atomic_write(&path, &json, "snapshot manifest")
}

/// Chooses a snapshot directory name based on `created`.
///
/// The timestamp format truncates to seconds; on the rare collision the name
/// gets a short counter suffix.
fn create_unique_snapshot_dir(snapshots_root: &Path, created: DateTime<Utc>) -> Result<PathBuf> {
    std::fs::create_dir_all(snapshots_root).map_err(|e| {
        PackError::io(
            format!("create snapshots directory '{}'", snapshots_root.display()),
            e,
        )
    })?;
    let stamp = created.format(SNAPSHOT_STAMP_FORMAT).to_string();
    let mut counter = 0u32;
    loop {
        let name = if counter == 0 {
            stamp.clone()
        } else {
            format!("{stamp}-{counter}")
        };
        let candidate = snapshots_root.join(name);
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => counter += 1,
            Err(error) => {
                return Err(PackError::io(
                    format!("create snapshot directory '{}'", candidate.display()),
                    error,
                ));
            }
        }
    }
}

fn atomic_write(path: &Path, bytes: &[u8], label: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| PackError::State(format!("{label} has no parent: '{}'", path.display())))?;
    for counter in 0u32.. {
        let tmp = parent.join(format!(
            ".{}.{}.{}.tmp",
            path.file_name().unwrap().to_string_lossy(),
            std::process::id(),
            counter
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(mut file) => {
                use std::io::Write;
                if let Err(error) = file
                    .write_all(bytes)
                    .and_then(|_| file.sync_all())
                    .and_then(|_| std::fs::rename(&tmp, path))
                {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(PackError::io(
                        format!("write {label} '{}'", path.display()),
                        error,
                    ));
                }
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(PackError::io(
                    format!("create temporary {label} '{}'", tmp.display()),
                    error,
                ));
            }
        }
    }
    unreachable!()
}

pub(crate) fn reject_symlink_components(root: &Path, path: &Path) -> Result<()> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| PackError::UnsafePath(path.to_path_buf()))?;
    let mut current = root.to_path_buf();
    for component in rel.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(PackError::UnsafePathComponent {
                    path: path.to_path_buf(),
                    component: current.display().to_string(),
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(PackError::io(
                    format!("stat '{}'", current.display()),
                    error,
                ));
            }
        }
    }
    Ok(())
}

/// Rebuilds a relative path from a forward-slash string.
fn rel_path_from_string(rel: &str) -> PathBuf {
    let mut path = PathBuf::new();
    for component in rel.split(['/', '\\']) {
        path.push(component);
    }
    path
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use super::*;
    use crate::fs::hashing::sha256_bytes;

    /// Creates a server root with a couple of managed files.
    fn make_server(tmp: &tempfile::TempDir) -> PathBuf {
        let root = tmp.path().join("server");
        std::fs::create_dir_all(root.join("mods")).unwrap();
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(root.join("mods/a.jar"), b"AAAA").unwrap();
        std::fs::write(root.join("config/b.toml"), b"BBBB").unwrap();
        root
    }

    fn paths_as_ref(paths: &[PathBuf]) -> Vec<&Path> {
        paths.iter().map(PathBuf::as_path).collect()
    }

    #[test]
    fn create_snapshot_stores_copies_and_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let root = make_server(&tmp);
        let paths = [root.join("mods/a.jar"), root.join("config/b.toml")];
        let tracked = ["mods/a.jar", "config/b.toml"];

        let snap = create_snapshot(&root, &paths_as_ref(&paths), &tracked).unwrap();

        assert!(snap.manifest_path().is_file());
        assert!(snap.files_root().join("mods/a.jar").is_file());
        assert!(snap.files_root().join("config/b.toml").is_file());

        assert_eq!(snap.manifest.files.len(), 2);
        assert_eq!(snap.manifest.files["mods/a.jar"].size, 4);
        assert_eq!(
            snap.manifest.files["mods/a.jar"].sha256,
            sha256_bytes(b"AAAA")
        );
        assert_eq!(snap.manifest.files["config/b.toml"].size, 4);
        assert_eq!(
            snap.manifest.files["config/b.toml"].sha256,
            sha256_bytes(b"BBBB")
        );
        assert_eq!(snap.manifest.tracked_paths, tracked);

        let reloaded = load_manifest(&snap.dir).unwrap();
        assert_eq!(reloaded.created, snap.manifest.created);
        assert_eq!(reloaded.files, snap.manifest.files);
        assert_eq!(reloaded.tracked_paths, tracked);
    }

    #[test]
    fn create_snapshot_skips_missing_and_non_regular_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = make_server(&tmp);
        std::fs::create_dir_all(root.join("mods/sub")).unwrap();
        let paths = [
            root.join("mods/a.jar"),
            root.join("mods/does-not-exist.jar"),
            root.join("mods/sub"),
        ];
        let tracked = ["mods/a.jar", "mods/does-not-exist.jar", "mods/sub"];

        let snap = create_snapshot(&root, &paths_as_ref(&paths), &tracked).unwrap();

        assert_eq!(snap.manifest.files.len(), 1);
        assert!(!snap.manifest.files.contains_key("mods/does-not-exist.jar"));
        assert!(!snap.manifest.files.contains_key("mods/sub"));
        assert_eq!(snap.manifest.tracked_paths.len(), 3);
    }

    #[test]
    fn restore_restores_originals_and_removes_new_tracked_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = make_server(&tmp);
        let paths = [
            root.join("mods/a.jar"),
            root.join("config/b.toml"),
            root.join("mods/new.jar"),
        ];
        let tracked = ["mods/a.jar", "config/b.toml", "mods/new.jar"];

        let snap = create_snapshot(&root, &paths_as_ref(&paths), &tracked).unwrap();
        assert_eq!(snap.manifest.files.len(), 2, "new.jar is skipped");

        std::fs::write(root.join("mods/a.jar"), b"CHANGED").unwrap();
        std::fs::write(root.join("config/b.toml"), b"CHANGED").unwrap();
        std::fs::write(root.join("mods/new.jar"), b"NEW").unwrap();

        restore_snapshot(&root, &snap).unwrap();

        assert_eq!(std::fs::read(root.join("mods/a.jar")).unwrap(), b"AAAA");
        assert_eq!(std::fs::read(root.join("config/b.toml")).unwrap(), b"BBBB");
        assert!(
            !root.join("mods/new.jar").exists(),
            "newly added tracked file should be removed"
        );
    }

    #[test]
    fn restore_does_not_touch_untracked_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = make_server(&tmp);
        std::fs::create_dir_all(root.join("world/region")).unwrap();
        std::fs::write(root.join("world/region/r.mca"), b"WORLD").unwrap();
        std::fs::write(root.join("unknown.txt"), b"UNTRACKED").unwrap();

        let paths = [root.join("mods/a.jar")];
        let snap = create_snapshot(&root, &paths_as_ref(&paths), &["mods/a.jar"]).unwrap();

        std::fs::write(root.join("mods/a.jar"), b"MUTATED").unwrap();
        std::fs::write(root.join("world/region/r.mca"), b"TOUCHED?").unwrap();
        std::fs::write(root.join("unknown.txt"), b"TOUCHED?").unwrap();

        restore_snapshot(&root, &snap).unwrap();

        assert_eq!(std::fs::read(root.join("mods/a.jar")).unwrap(), b"AAAA");
        assert_eq!(
            std::fs::read(root.join("world/region/r.mca")).unwrap(),
            b"TOUCHED?",
            "persistent world data must not be touched"
        );
        assert_eq!(
            std::fs::read(root.join("unknown.txt")).unwrap(),
            b"TOUCHED?",
            "untracked files must not be touched"
        );
    }

    #[test]
    fn list_snapshots_returns_newest_first_and_empty_when_none() {
        let tmp = tempfile::tempdir().unwrap();
        let root = make_server(&tmp);

        assert!(list_snapshots(&root).unwrap().is_empty());

        let paths = [root.join("mods/a.jar")];
        let first = create_snapshot(&root, &paths_as_ref(&paths), &["mods/a.jar"]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let second = create_snapshot(&root, &paths_as_ref(&paths), &["mods/a.jar"]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let third = create_snapshot(&root, &paths_as_ref(&paths), &["mods/a.jar"]).unwrap();

        let list = list_snapshots(&root).unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].dir, third.dir);
        assert_eq!(list[1].dir, second.dir);
        assert_eq!(list[2].dir, first.dir);
    }

    #[test]
    fn state_refresh_flag_round_trips_and_defaults_to_false() {
        let tmp = tempfile::tempdir().unwrap();
        let root = make_server(&tmp);
        let paths = [root.join("mods/a.jar")];

        let files = create_snapshot(&root, &paths_as_ref(&paths), &["mods/a.jar"]).unwrap();
        let refresh = create_state_refresh_snapshot(&root, &[], &[".packctl/state.json"]).unwrap();

        assert!(!load_manifest(&files.dir).unwrap().state_refresh);
        assert!(load_manifest(&refresh.dir).unwrap().state_refresh);
        let on_disk = std::fs::read_to_string(files.manifest_path()).unwrap();
        assert!(
            !on_disk.contains("state_refresh"),
            "file snapshots keep the old manifest shape: {on_disk}"
        );
    }

    #[test]
    fn rollback_target_skips_state_refresh_snapshots() {
        let tmp = tempfile::tempdir().unwrap();
        let root = make_server(&tmp);
        let paths = [root.join("mods/a.jar")];

        assert!(rollback_target(&[]).is_none());

        let first = create_state_refresh_snapshot(&root, &[], &[".packctl/state.json"]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let list = list_snapshots(&root).unwrap();
        let (target, skipped) = rollback_target(&list).unwrap();
        assert_eq!(
            (target.dir.as_path(), skipped),
            (first.dir.as_path(), 0),
            "with only state-refresh snapshots the newest one is restored"
        );

        let update = create_snapshot(&root, &paths_as_ref(&paths), &["mods/a.jar"]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        create_state_refresh_snapshot(&root, &[], &[".packctl/state.json"]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        create_state_refresh_snapshot(&root, &[], &[".packctl/state.json"]).unwrap();

        let list = list_snapshots(&root).unwrap();
        let (target, skipped) = rollback_target(&list).unwrap();
        assert_eq!((target.dir.as_path(), skipped), (update.dir.as_path(), 2));
    }

    #[test]
    fn restored_snapshots_and_the_change_they_undid_are_passed_over() {
        let tmp = tempfile::tempdir().unwrap();
        let root = make_server(&tmp);
        let paths = [root.join("mods/a.jar")];
        let pause = || std::thread::sleep(std::time::Duration::from_millis(15));

        let older = create_snapshot(&root, &paths_as_ref(&paths), &["mods/a.jar"]).unwrap();
        pause();
        let newer = create_snapshot(&root, &paths_as_ref(&paths), &["mods/a.jar"]).unwrap();
        pause();
        // A refresh recorded after `newer`, undone by the rollback below.
        create_state_refresh_snapshot(&root, &[], &[".packctl/state.json"]).unwrap();
        pause();

        let list = list_snapshots(&root).unwrap();
        let (target, _) = rollback_target(&list).unwrap();
        assert_eq!(target.dir, newer.dir);
        mark_restored(target).unwrap();

        // The next rollback goes one step further back.
        let list = list_snapshots(&root).unwrap();
        let (target, skipped) = rollback_target(&list).unwrap();
        assert_eq!((target.dir.as_path(), skipped), (older.dir.as_path(), 0));
        mark_restored(target).unwrap();
        assert!(rollback_target(&list_snapshots(&root).unwrap()).is_none());

        // A change made after the rollbacks is a normal target again.
        pause();
        let later = create_snapshot(&root, &paths_as_ref(&paths), &["mods/a.jar"]).unwrap();
        let list = list_snapshots(&root).unwrap();
        assert_eq!(rollback_target(&list).unwrap().0.dir, later.dir);
    }

    #[test]
    fn restore_uses_manifest_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let root = make_server(&tmp);
        let paths = [root.join("mods/a.jar"), root.join("config/b.toml")];
        let snap = create_snapshot(
            &root,
            &paths_as_ref(&paths),
            &["mods/a.jar", "config/b.toml"],
        )
        .unwrap();

        std::fs::write(root.join("mods/a.jar"), b"CHANGED").unwrap();

        let disk_manifest = load_manifest(&snap.dir).unwrap();
        let misleading = Snapshot {
            dir: snap.dir.clone(),
            created: disk_manifest.created,
            manifest: SnapshotManifest {
                created: disk_manifest.created,
                files: HashMap::new(),
                tracked_paths: Vec::new(),
                state_refresh: false,
                restored: None,
            },
        };

        restore_snapshot(&root, &misleading).unwrap();

        assert_eq!(
            std::fs::read(root.join("mods/a.jar")).unwrap(),
            b"AAAA",
            "restore must trust the manifest on disk, not the in-memory copy"
        );
    }

    #[cfg(unix)]
    #[test]
    fn restore_rejects_symlink_target_before_deleting_additions() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = make_server(&tmp);
        let paths = [root.join("mods/a.jar"), root.join("mods/new.jar")];
        let snap = create_snapshot(
            &root,
            &paths_as_ref(&paths),
            &["mods/a.jar", "mods/new.jar"],
        )
        .unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::remove_dir_all(root.join("mods")).unwrap();
        symlink(&outside, root.join("mods")).unwrap();
        std::fs::write(outside.join("new.jar"), b"must remain").unwrap();
        assert!(restore_snapshot(&root, &snap).is_err());
        assert_eq!(
            std::fs::read(outside.join("new.jar")).unwrap(),
            b"must remain"
        );
    }

    #[test]
    fn prune_keeps_the_newest_snapshots() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        let mut made = Vec::new();
        for _ in 0..4 {
            let file = root.join("a.txt");
            made.push(create_snapshot(root, &[file.as_path()], &["a.txt"]).unwrap());
        }
        assert!(prune_snapshots(root, 10).unwrap().is_empty());
        let removed = prune_snapshots(root, 2).unwrap();
        assert_eq!(removed.len(), 2);
        let left: Vec<PathBuf> = list_snapshots(root)
            .unwrap()
            .into_iter()
            .map(|s| s.dir)
            .collect();
        let newest: Vec<PathBuf> = list_snapshots_sorted(&made).into_iter().take(2).collect();
        assert_eq!(left, newest);
        assert_eq!(
            prune_snapshots(root, 0).unwrap().len(),
            1,
            "at least one is kept"
        );
        assert_eq!(list_snapshots(root).unwrap().len(), 1);
    }

    fn list_snapshots_sorted(made: &[Snapshot]) -> Vec<PathBuf> {
        let mut sorted = made.to_vec();
        sorted.sort_by(|a, b| {
            b.created
                .cmp(&a.created)
                .then_with(|| b.dir.file_name().cmp(&a.dir.file_name()))
        });
        sorted.into_iter().map(|s| s.dir).collect()
    }
}
