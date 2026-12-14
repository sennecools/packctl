//! Kept stages: `packctl plan --stage-only` keeps the prepared pack under
//! `.packctl/staged/<plan digest>/`, and `packctl update --apply-staged
//! <digest>` applies exactly that plan later, without downloading again.
//!
//! Applying re-hashes every staged file against the stage manifest, plans
//! again against the live server and refuses with [`PackError::Drift`] when
//! the new digest differs: the server, the overlay, `.packctlignore`, the
//! recorded state or the profile changed since the plan was reviewed.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::core::report::{PlanReport, build_report, plan_digest};
use crate::core::reserved::STATE_DIR;
use crate::core::updater::{PreparedUpdate, StateSource, Updater, planning_view};
use crate::error::{PackError, Result};
use crate::fs::copy::remove_tree;
use crate::fs::hashing::hash_files_parallel;
use crate::fs::paths::{normalize_relative, safe_join};
use crate::providers::{
    PackArtifact, PackRequirements, PackVersion, PreparedFile, PreparedPack, VersionSelector,
};

/// Folder under the state directory that holds kept stages.
pub const STAGED_DIR: &str = "staged";

/// Version of `stage.json`.
const STAGE_SCHEMA_VERSION: u32 = 1;

/// Name of the manifest inside a stage folder.
const MANIFEST: &str = "stage.json";

/// Worker threads used to verify staged files.
const HASH_CONCURRENCY: usize = 8;

/// One staged pack file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// `stage.json`: what was staged, for which plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageManifest {
    pub schema_version: u32,
    pub plan_digest: String,
    pub created: DateTime<Utc>,
    pub profile: String,
    pub provider: String,
    pub project: Option<String>,
    pub pack_name: String,
    pub version: PackVersion,
    /// The staged pack tree, relative to the stage folder.
    pub pack_root: String,
    pub requirements: Option<PackRequirements>,
    pub notices: Vec<String>,
    pub artifact: Option<PackArtifact>,
    pub files: Vec<StagedFile>,
}

/// The folder holding every kept stage of a server.
pub fn staged_root(server_root: &Path) -> PathBuf {
    server_root.join(STATE_DIR).join(STAGED_DIR)
}

/// True for a well-formed plan digest (64 lowercase hex characters).
pub fn is_plan_digest(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Prepares an update, keeps the prepared pack as a stage, and returns the
/// prepared update (its pack now lives in the stage), the report (with
/// `staged: true`) and the stage folder. The live server is not touched;
/// only the newest stage is kept.
pub async fn stage_update(
    updater: &Updater,
    selector: &VersionSelector,
) -> Result<(PreparedUpdate, PlanReport, PathBuf)> {
    let server_root = &updater.profile.server.root;
    let base = staged_root(server_root);
    std::fs::create_dir_all(&base)
        .map_err(|e| PackError::io(format!("create '{}'", base.display()), e))?;
    let prepared = updater.prepare_update_in(selector, Some(&base)).await?;
    let report = build_report(&updater.profile, &prepared, true)?;
    let dir = keep_stage(&prepared, &report, &base, &updater.profile.name)?;
    Ok((prepared, report, dir))
}

/// Moves the prepared pack of `prepared` into `base/<digest>/`, writes its
/// manifest, and removes every older stage.
fn keep_stage(
    prepared: &PreparedUpdate,
    report: &PlanReport,
    base: &Path,
    profile: &str,
) -> Result<PathBuf> {
    let staging = prepared.staging.as_ref().ok_or_else(|| {
        PackError::Other("the prepared update has no staging folder to keep".to_string())
    })?;
    let pack_root = prepared
        .prepared
        .root
        .strip_prefix(&staging.root)
        .map_err(|_| {
            PackError::Other(format!(
                "the prepared pack '{}' is outside its staging folder",
                prepared.prepared.root.display()
            ))
        })?
        .to_string_lossy()
        .replace('\\', "/");
    let dir = base.join(&report.plan_digest);
    if dir.exists() {
        remove_tree(&dir)?;
    }
    std::fs::rename(&staging.root, &dir).map_err(|e| {
        PackError::io(
            format!(
                "keep stage '{}' as '{}'",
                staging.root.display(),
                dir.display()
            ),
            e,
        )
    })?;
    let manifest = StageManifest {
        schema_version: STAGE_SCHEMA_VERSION,
        plan_digest: report.plan_digest.clone(),
        created: Utc::now(),
        profile: profile.to_string(),
        provider: prepared.source.provider.clone(),
        project: prepared.source.project.clone(),
        pack_name: prepared.prepared.name.clone(),
        version: prepared.prepared.version.clone(),
        pack_root,
        requirements: prepared.prepared.requirements.clone(),
        notices: prepared.prepared.notices.clone(),
        artifact: prepared.prepared.artifact.clone(),
        files: prepared
            .prepared
            .files
            .iter()
            .map(|file| StagedFile {
                path: file.rel_path.to_string_lossy().replace('\\', "/"),
                size: file.size,
                sha256: file.sha256.clone(),
            })
            .collect(),
    };
    let json = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| PackError::Other(format!("serialize stage manifest: {e}")))?;
    crate::core::state::write_atomically(&dir.join(MANIFEST), &json, "stage manifest")?;
    remove_other_stages(base, &report.plan_digest)?;
    Ok(dir)
}

/// Removes every kept stage in `base` except `keep`.
fn remove_other_stages(base: &Path, keep: &str) -> Result<()> {
    let entries = std::fs::read_dir(base)
        .map_err(|e| PackError::io(format!("list '{}'", base.display()), e))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name != keep && is_plan_digest(&name) && entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_tree(&entry.path())?;
        }
    }
    Ok(())
}

/// Removes the stage for `digest`, if it is there.
pub fn remove_stage(server_root: &Path, digest: &str) -> Result<()> {
    if !is_plan_digest(digest) {
        return Ok(());
    }
    let dir = staged_root(server_root).join(digest);
    if dir.exists() {
        remove_tree(&dir)?;
    }
    Ok(())
}

/// Loads the stage for `digest` and checks that its files are exactly the
/// ones it recorded.
pub fn load_stage(server_root: &Path, digest: &str) -> Result<(StageManifest, PreparedPack)> {
    if !is_plan_digest(digest) {
        return Err(PackError::Config(format!(
            "'{digest}' is not a plan digest (64 lowercase hex characters from 'packctl plan --stage-only')"
        )));
    }
    let dir = staged_root(server_root).join(digest);
    let manifest_path = dir.join(MANIFEST);
    let bytes = match std::fs::read(&manifest_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(PackError::NotFound(format!(
                "no staged plan {digest}; run 'packctl plan --stage-only' first"
            )));
        }
        Err(error) => {
            return Err(PackError::io(
                format!("read '{}'", manifest_path.display()),
                error,
            ));
        }
    };
    let manifest: StageManifest = serde_json::from_slice(&bytes).map_err(|e| {
        PackError::Parse(format!("stage manifest '{}': {e}", manifest_path.display()))
    })?;
    if manifest.schema_version != STAGE_SCHEMA_VERSION || manifest.plan_digest != digest {
        return Err(PackError::Drift(format!(
            "the stage manifest for {digest} does not describe that plan; run 'packctl plan --stage-only' again"
        )));
    }
    let pack_root = safe_join(&dir, Path::new(&manifest.pack_root))?;
    let files = verify_files(&pack_root, &manifest.files)?;
    let prepared = PreparedPack {
        name: manifest.pack_name.clone(),
        version: manifest.version.clone(),
        root: pack_root,
        files,
        requirements: manifest.requirements.clone(),
        notices: manifest.notices.clone(),
        artifact: manifest.artifact.clone(),
    };
    Ok((manifest, prepared))
}

/// Checks the staged tree under `root` holds exactly `expected`, with the
/// recorded sizes and hashes, and no symlinks.
fn verify_files(root: &Path, expected: &[StagedFile]) -> Result<Vec<PreparedFile>> {
    let drift = |detail: String| {
        PackError::Drift(format!(
            "the staged pack changed since it was staged ({detail}); run 'packctl plan --stage-only' again"
        ))
    };
    let mut on_disk = Vec::new();
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|e| drift(e.to_string()))?;
        if entry.file_type().is_symlink() {
            return Err(drift(format!("symlink '{}'", entry.path().display())));
        }
        if entry.file_type().is_file() {
            let rel = entry
                .path()
                .strip_prefix(root)
                .map_err(|_| drift("a file outside the stage".to_string()))?;
            on_disk.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    on_disk.sort();
    let mut listed: Vec<String> = expected.iter().map(|f| f.path.clone()).collect();
    listed.sort();
    if on_disk != listed {
        return Err(drift("files were added or removed".to_string()));
    }

    let mut files = Vec::with_capacity(expected.len());
    let mut paths = Vec::with_capacity(expected.len());
    for file in expected {
        let rel = normalize_relative(Path::new(&file.path))?;
        let full = safe_join(root, &rel)?;
        let size = std::fs::metadata(&full)
            .map_err(|e| PackError::io(format!("stat '{}'", full.display()), e))?
            .len();
        if size != file.size {
            return Err(drift(format!("'{}' has another size", file.path)));
        }
        paths.push(full);
        files.push(PreparedFile {
            rel_path: rel,
            size: file.size,
            sha256: file.sha256.clone(),
        });
    }
    for ((_, actual), file) in hash_files_parallel(&paths, HASH_CONCURRENCY)?
        .into_iter()
        .zip(expected)
    {
        if actual != file.sha256 {
            return Err(drift(format!("'{}' has other content", file.path)));
        }
    }
    Ok(files)
}

impl Updater {
    /// Prepares the update a kept stage describes, against the live server
    /// as it is now. Refuses with [`PackError::Drift`] unless the plan still
    /// has the digest it was staged with.
    pub fn prepare_staged(&self, digest: &str) -> Result<PreparedUpdate> {
        let server_root = &self.profile.server.root;
        let (manifest, prepared) = load_stage(server_root, digest)?;
        let source = StateSource::for_profile(&self.profile);
        if manifest.provider != source.provider || manifest.project != source.project {
            return Err(PackError::Drift(format!(
                "the profile follows another pack than when {digest} was staged; run 'packctl plan --stage-only' again"
            )));
        }
        let state = planning_view(self.load_state()?, &source);
        let prepared = self.plan_prepared(state, source, prepared, None, Vec::new())?;
        let now = plan_digest(&self.profile, &prepared)?;
        if now != digest {
            return Err(PackError::Drift(format!(
                "the server changed since plan {digest} was staged (the plan is now {now}); nothing was changed. Review it again with 'packctl plan --stage-only'."
            )));
        }
        Ok(prepared)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::controllers::ServerStatus;
    use crate::core::patches::{PatchBase, PatchOutcome, VersionPatch};
    use crate::core::planner::{PreservedPath, PreservedReason};
    use crate::core::updater::{BLOCKED_LOADER, ExecuteOptions};
    use crate::testutil::{FakeController, FakeProvider, test_profile, tree_snapshot, write_files};

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        overlay: PathBuf,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("server");
        let overlay = tmp.path().join("overlay");
        std::fs::create_dir_all(&root).unwrap();
        Fixture {
            _tmp: tmp,
            root,
            overlay,
        }
    }

    fn updater(
        fx: &Fixture,
        provider: FakeProvider,
        controller: &FakeController,
        tune: impl FnOnce(&mut crate::config::profile::ServerProfile),
    ) -> Updater {
        let mut profile = test_profile(&fx.root, &fx.overlay);
        tune(&mut profile);
        Updater::new(profile, Box::new(provider), Box::new(controller.clone()))
    }

    fn read(root: &Path, rel: &str) -> String {
        std::fs::read_to_string(root.join(rel)).unwrap()
    }

    fn snapshot_count(root: &Path) -> usize {
        std::fs::read_dir(root.join(".packctl/snapshots"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn stage_then_apply_staged_updates_and_removes_the_stage() {
        let fx = fixture();
        write_files(&fx.overlay, &[("config/extra.toml", b"mine".as_slice())]);
        let controller = FakeController::new();
        let updater = updater(&fx, FakeProvider::single(), &controller, |_| {});

        let (_, report, dir) = stage_update(&updater, &VersionSelector::Latest)
            .await
            .unwrap();
        assert!(is_plan_digest(&report.plan_digest));
        assert!(report.staged);
        assert_eq!(report.schema_version, 1);
        assert_eq!(report.target_version, "2.0");
        assert_eq!(report.artifact_id.as_deref(), Some("file-v2"));
        assert_eq!(report.artifact_sha256.as_ref().map(String::len), Some(64));
        assert_eq!(report.artifact_sha1.as_ref().map(String::len), Some(40));
        assert!(
            report
                .added
                .iter()
                .any(|f| f.path == Path::new("mods/upstream.jar"))
        );
        assert!(
            report.blocked_reasons.is_empty(),
            "{:?}",
            report.blocked_reasons
        );
        assert!(!report.up_to_date);
        assert!(dir.join("stage.json").is_file());
        assert!(
            !fx.root.join("mods").exists(),
            "staging never touches the server"
        );

        let again = updater
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        assert_eq!(
            plan_digest(&updater.profile, &again).unwrap(),
            report.plan_digest,
            "the digest is stable across plans"
        );

        let prepared = updater.prepare_staged(&report.plan_digest).unwrap();
        let outcome = updater
            .execute(&prepared, &ExecuteOptions::default())
            .await
            .unwrap();
        assert!(outcome.committed);
        remove_stage(&fx.root, &report.plan_digest).unwrap();
        assert!(!dir.exists());
        assert_eq!(read(&fx.root, "mods/upstream.jar"), "UP");
        assert_eq!(read(&fx.root, "config/extra.toml"), "mine");
        assert_eq!(controller.log(), vec!["stop", "start"]);
    }

    #[tokio::test]
    async fn a_newer_stage_replaces_older_ones() {
        let fx = fixture();
        let controller = FakeController::new();
        let updater = updater(&fx, FakeProvider::two_versions(), &controller, |_| {});
        let (_, first, first_dir) = stage_update(&updater, &VersionSelector::Id("id-1".into()))
            .await
            .unwrap();
        let (_, second, _) = stage_update(&updater, &VersionSelector::Latest)
            .await
            .unwrap();
        assert_ne!(first.plan_digest, second.plan_digest);
        assert!(!first_dir.exists());
        assert!(matches!(
            updater.prepare_staged(&first.plan_digest),
            Err(PackError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn apply_staged_refuses_live_drift_and_changes_nothing() {
        let fx = fixture();
        write_files(&fx.root, &[("config/upstream.toml", b"old".as_slice())]);
        write_files(&fx.overlay, &[("config/extra.toml", b"mine".as_slice())]);
        let controller = FakeController::new();
        let updater = updater(&fx, FakeProvider::single(), &controller, |_| {});
        let (_, report, _) = stage_update(&updater, &VersionSelector::Latest)
            .await
            .unwrap();

        write_files(&fx.root, &[("config/upstream.toml", b"edited".as_slice())]);
        let before = tree_snapshot(&fx.root);
        assert!(matches!(
            updater.prepare_staged(&report.plan_digest),
            Err(PackError::Drift(_))
        ));
        assert_eq!(tree_snapshot(&fx.root), before);
        assert!(controller.log().is_empty());

        write_files(&fx.root, &[("config/upstream.toml", b"old".as_slice())]);
        updater.prepare_staged(&report.plan_digest).unwrap();

        write_files(&fx.overlay, &[("config/extra.toml", b"changed".as_slice())]);
        assert!(matches!(
            updater.prepare_staged(&report.plan_digest),
            Err(PackError::Drift(_))
        ));
    }

    #[tokio::test]
    async fn apply_staged_refuses_a_tampered_stage() {
        let fx = fixture();
        let controller = FakeController::new();
        let updater = updater(&fx, FakeProvider::single(), &controller, |_| {});
        let (_, report, dir) = stage_update(&updater, &VersionSelector::Latest)
            .await
            .unwrap();
        std::fs::write(dir.join("server/mods/upstream.jar"), b"EVIL").unwrap();
        assert!(matches!(
            updater.prepare_staged(&report.plan_digest),
            Err(PackError::Drift(_))
        ));
        std::fs::write(dir.join("server/mods/upstream.jar"), b"UP").unwrap();
        std::fs::write(dir.join("server/mods/extra.jar"), b"X").unwrap();
        assert!(matches!(
            updater.prepare_staged(&report.plan_digest),
            Err(PackError::Drift(_))
        ));
        assert!(matches!(
            updater.prepare_staged("not-a-digest"),
            Err(PackError::Config(_))
        ));
    }

    #[tokio::test]
    async fn ignored_runtime_files_are_never_overwritten_by_the_overlay() {
        let fx = fixture();
        write_files(
            &fx.root,
            &[
                ("config/luckperms/luckperms-h2.mv.db", b"LIVE-DB".as_slice()),
                ("world/data.mv.db", b"WORLD".as_slice()),
                (
                    ".packctlignore",
                    b"config/luckperms\n**/*.mv.db\n".as_slice(),
                ),
            ],
        );
        write_files(
            &fx.overlay,
            &[
                ("config/luckperms/luckperms-h2.mv.db", b"STALE".as_slice()),
                ("config/other.toml", b"other".as_slice()),
            ],
        );
        let controller = FakeController::new();
        let updater = updater(&fx, FakeProvider::single(), &controller, |_| {});
        let prepared = updater
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        assert_eq!(prepared.overlay_files.len(), 1);
        assert!(prepared.plan.preserved.contains(&PreservedPath {
            path: PathBuf::from("config/luckperms/luckperms-h2.mv.db"),
            reason: PreservedReason::OverlayIgnored,
        }));
        let report = build_report(&updater.profile, &prepared, false).unwrap();
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.starts_with("Overlay file not applied")),
            "{:?}",
            report.warnings
        );

        updater
            .execute(&prepared, &ExecuteOptions::default())
            .await
            .unwrap();
        assert_eq!(
            read(&fx.root, "config/luckperms/luckperms-h2.mv.db"),
            "LIVE-DB"
        );
        assert_eq!(read(&fx.root, "config/other.toml"), "other");
    }

    #[tokio::test]
    async fn execute_refuses_an_ignored_overlay_file_slipped_into_a_plan() {
        let fx = fixture();
        write_files(&fx.root, &[(".packctlignore", b"**/*.mv.db\n".as_slice())]);
        write_files(&fx.overlay, &[("config/a.mv.db", b"STALE".as_slice())]);
        let controller = FakeController::new();
        let updater = updater(&fx, FakeProvider::single(), &controller, |_| {});
        let mut prepared = updater
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        prepared.overlay_files = crate::core::overlay::OverlayEngine::new(fx.overlay.clone())
            .scan()
            .unwrap();
        let error = updater
            .execute(&prepared, &ExecuteOptions::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains(".packctlignore"), "{error}");
        assert!(controller.log().is_empty());
        assert!(!fx.root.join("config/a.mv.db").exists());
    }

    fn motd_provider() -> FakeProvider {
        FakeProvider::new(&[(
            "v2",
            "Pack 2.0",
            &[
                ("mods/upstream.jar", b"UP".as_slice()),
                (
                    "config/motd.conf",
                    b"# motd\r\nmotd=\"Pack v1.0\"\r\n".as_slice(),
                ),
            ],
        )])
    }

    #[tokio::test]
    async fn version_patches_apply_after_sync_and_converge() {
        let fx = fixture();
        write_files(
            &fx.root,
            &[
                (
                    "config/MiniMOTD/main.conf",
                    b"line=\"ATM v1.9\"\n".as_slice(),
                ),
                (".packctlignore", b"config/MiniMOTD\n".as_slice()),
            ],
        );
        let controller = FakeController::new();
        let updater = updater(&fx, motd_provider(), &controller, |profile| {
            profile.update.version_patches = vec![
                VersionPatch::new("config/motd.conf", r"Pack v[0-9.]+", "Pack v{version}").unwrap(),
                VersionPatch::new(
                    "config/MiniMOTD/main.conf",
                    r"ATM v[0-9.]+",
                    "ATM v{version}",
                )
                .unwrap(),
            ];
        });
        let prepared = updater
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        let previews = &prepared.plan.version_patches;
        assert_eq!(previews.len(), 2);
        assert_eq!(
            (previews[0].base, previews[0].outcome),
            (PatchBase::Pack, PatchOutcome::Patch)
        );
        assert_eq!(
            (previews[1].base, previews[1].outcome),
            (PatchBase::Live, PatchOutcome::Patch)
        );

        let outcome = updater
            .execute(&prepared, &ExecuteOptions::default())
            .await
            .unwrap();
        assert_eq!(outcome.patched, 2);
        assert_eq!(
            read(&fx.root, "config/motd.conf"),
            "# motd\r\nmotd=\"Pack v2.0\"\r\n"
        );
        assert_eq!(
            read(&fx.root, "config/MiniMOTD/main.conf"),
            "line=\"ATM v2.0\"\n"
        );

        let again = updater
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        assert!(again.plan.is_empty(), "{:?}", again.plan);
        assert!(!again.needs_state_commit(), "patched files stay accepted");
        assert!(
            again
                .plan
                .version_patches
                .iter()
                .all(|p| p.outcome == PatchOutcome::UpToDate)
        );
    }

    #[tokio::test]
    async fn version_patch_on_an_overlay_file_is_skipped_with_a_warning() {
        let fx = fixture();
        write_files(
            &fx.overlay,
            &[("config/motd.conf", b"motd=Pack v0.1".as_slice())],
        );
        let controller = FakeController::new();
        let updater = updater(&fx, motd_provider(), &controller, |profile| {
            profile.update.version_patches = vec![
                VersionPatch::new("config/motd.conf", r"Pack v[0-9.]+", "Pack v{version}").unwrap(),
            ];
        });
        let prepared = updater
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        assert_eq!(prepared.plan.version_patches[0].base, PatchBase::Overlay);
        assert!(
            prepared
                .plan
                .notices
                .iter()
                .any(|n| n.message.starts_with("Version patch skipped"))
        );
        updater
            .execute(&prepared, &ExecuteOptions::default())
            .await
            .unwrap();
        assert_eq!(read(&fx.root, "config/motd.conf"), "motd=Pack v0.1");
    }

    #[tokio::test]
    async fn max_snapshots_keeps_only_the_newest() {
        let fx = fixture();
        let controller = FakeController::new();
        let updater = updater(&fx, FakeProvider::two_versions(), &controller, |profile| {
            profile.update.max_snapshots = Some(1);
        });
        for selector in [VersionSelector::Id("id-1".into()), VersionSelector::Latest] {
            let prepared = updater.prepare_update(&selector).await.unwrap();
            updater
                .execute(&prepared, &ExecuteOptions::force_sync())
                .await
                .unwrap();
        }
        assert_eq!(snapshot_count(&fx.root), 1);
        let snapshots = crate::core::snapshot::list_snapshots(&fx.root).unwrap();
        assert!(
            snapshots[0]
                .manifest
                .tracked_paths
                .contains(&"mods/c.jar".to_string()),
            "the newest snapshot (1.0 -> 2.0) survives"
        );
    }

    #[tokio::test]
    async fn no_lifecycle_trusts_the_caller_and_never_touches_the_controller() {
        let fx = fixture();
        // An orchestrator stopped only the game process, so the instance still reports running.
        let controller = FakeController::new();
        let updater = updater(&fx, FakeProvider::single(), &controller, |_| {});
        let prepared = updater
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        let options = ExecuteOptions {
            no_lifecycle: true,
            ..ExecuteOptions::default()
        };
        let outcome = updater.execute(&prepared, &options).await.unwrap();
        assert!(outcome.committed);
        assert_eq!(controller.status_queries(), 0);
        assert!(controller.log().is_empty());
        assert_eq!(controller.status_value(), ServerStatus::Running);
        assert_eq!(read(&fx.root, "mods/upstream.jar"), "UP");
    }

    fn quest_provider() -> FakeProvider {
        FakeProvider::new(&[
            (
                "id-2",
                "2.0",
                &[
                    ("mods/quests.jar", b"Q".as_slice()),
                    ("config/ftbquests/quests/chapters/a.snbt", b"A2".as_slice()),
                    (
                        "config/ftbquests/quests/reward_tables/0C5D.snbt",
                        b"R".as_slice(),
                    ),
                ],
            ),
            (
                "id-1",
                "1.0",
                &[
                    ("mods/quests.jar", b"Q".as_slice()),
                    ("config/ftbquests/quests/chapters/a.snbt", b"A1".as_slice()),
                    (
                        "config/ftbquests/quests/reward_tables/0C5D.snbt",
                        b"R".as_slice(),
                    ),
                ],
            ),
        ])
    }

    #[tokio::test]
    async fn upstream_owned_tree_converges_without_force_sync() {
        let fx = fixture();
        let controller = FakeController::new();
        let owned = |profile: &mut crate::config::profile::ServerProfile| {
            profile.update.upstream_owned = crate::core::ignore::PathGlobs::parse(
                "upstream_owned",
                &["config/ftbquests/quests/**".to_string()],
            )
            .unwrap();
        };
        let updater = updater(&fx, quest_provider(), &controller, owned);
        let v1 = updater
            .prepare_update(&VersionSelector::Query("1.0".to_string()))
            .await
            .unwrap();
        updater
            .execute(&v1, &ExecuteOptions::default())
            .await
            .unwrap();

        // The mod renames, rewrites and adds quest files at runtime.
        let quests = fx.root.join("config/ftbquests/quests");
        std::fs::rename(
            quests.join("reward_tables/0C5D.snbt"),
            quests.join("reward_tables/seed_bag.snbt"),
        )
        .unwrap();
        write_files(
            &fx.root,
            &[
                (
                    "config/ftbquests/quests/chapters/a.snbt",
                    b"A1 rewritten".as_slice(),
                ),
                (
                    "config/ftbquests/quests/chapters/extra.snbt",
                    b"mod-made".as_slice(),
                ),
                (
                    "config/ftbquests/quests/lang/en_us.snbt",
                    b"translated".as_slice(),
                ),
                (
                    ".packctlignore",
                    b"config/ftbquests/quests/lang\n".as_slice(),
                ),
            ],
        );

        let plain = updater_without_owned(&fx, &controller);
        let blocked = plain
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        assert!(blocked.needs_force_sync(), "without upstream_owned");

        let prepared = updater
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        assert!(!prepared.needs_force_sync(), "{:#?}", prepared.plan);
        assert!(prepared.blocked_reasons().is_empty());
        let options = ExecuteOptions {
            no_lifecycle: true,
            ..ExecuteOptions::default()
        };
        let before_stop = controller.log().len();
        assert!(
            updater
                .execute(&prepared, &options)
                .await
                .unwrap()
                .committed
        );
        assert_eq!(controller.log().len(), before_stop, "--no-lifecycle");

        assert_eq!(
            read(&fx.root, "config/ftbquests/quests/chapters/a.snbt"),
            "A2"
        );
        assert_eq!(
            read(&fx.root, "config/ftbquests/quests/reward_tables/0C5D.snbt"),
            "R"
        );
        assert_eq!(
            read(&fx.root, "config/ftbquests/quests/lang/en_us.snbt"),
            "translated"
        );
        assert!(!quests.join("reward_tables/seed_bag.snbt").exists());
        assert!(!quests.join("chapters/extra.snbt").exists());
        let again = updater
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        assert!(!again.needs_state_commit(), "{:#?}", again.plan);

        // A hand-made file outside the upstream-owned tree still blocks.
        write_files(&fx.root, &[("config/admin.toml", b"mine".as_slice())]);
        let outside = updater
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        assert_eq!(
            outside.plan.unmanaged_removals,
            vec![PathBuf::from("config/admin.toml")]
        );
        assert_eq!(outside.blocked_reasons()[0].code, "force_sync_required");
        assert!(updater.execute(&outside, &options).await.is_err());
        assert_eq!(read(&fx.root, "config/admin.toml"), "mine");
    }

    fn updater_without_owned(fx: &Fixture, controller: &FakeController) -> Updater {
        updater(fx, quest_provider(), controller, |_| {})
    }

    fn loader_provider(version: &str) -> FakeProvider {
        let variables = format!("MODLOADER=NeoForge\nMODLOADER_VERSION={version}\n");
        FakeProvider {
            versions: vec![(
                "v2".to_string(),
                "2.0".to_string(),
                vec![
                    ("mods/upstream.jar".to_string(), b"UP".to_vec()),
                    ("variables.txt".to_string(), variables.into_bytes()),
                ],
            )],
        }
    }

    #[tokio::test]
    async fn a_newer_target_loader_blocks_and_is_reported() {
        let fx = fixture();
        write_files(
            &fx.root,
            &[(
                "run.sh",
                b"java @user_jvm_args.txt @libraries/net/neoforged/neoforge/21.1.265/unix_args.txt \"$@\"\n"
                    .as_slice(),
            )],
        );
        let controller = FakeController::new();
        let newer = updater(&fx, loader_provider("21.1.300"), &controller, |_| {});
        let prepared = newer
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        let report = build_report(&newer.profile, &prepared, false).unwrap();
        assert!(report.loader_changed);
        let old = report.old_loader.as_ref().unwrap();
        assert_eq!(old.version.as_deref(), Some("21.1.265"));
        assert_eq!(old.source, crate::core::loader::LoaderSource::Script);
        assert_eq!(
            report.new_loader.as_ref().unwrap().version.as_deref(),
            Some("21.1.300")
        );
        assert!(
            report
                .blocked_reasons
                .iter()
                .any(|r| r.code == BLOCKED_LOADER)
        );
        let json = serde_json::to_value(&report).unwrap();
        for key in [
            "schema_version",
            "plan_digest",
            "current_version",
            "target_version",
            "artifact_id",
            "artifact_sha1",
            "artifact_sha256",
            "loader_changed",
            "old_loader",
            "new_loader",
            "added",
            "updated",
            "removed",
            "preserved",
            "version_patches",
            "warnings",
            "blocked_reasons",
        ] {
            assert!(json.get(key).is_some(), "missing {key}");
        }
        assert_eq!(json["old_loader"]["kind"], "NeoForge");

        let older = updater(&fx, loader_provider("21.1.234"), &controller, |_| {});
        let prepared = older
            .prepare_update(&VersionSelector::Latest)
            .await
            .unwrap();
        assert!(prepared.loader_changed());
        assert!(
            prepared.blocked_reasons().is_empty(),
            "an older loader patch is not an upgrade"
        );
    }
}
