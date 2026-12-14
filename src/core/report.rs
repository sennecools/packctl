//! The machine-readable plan (`packctl plan --json`) and its digest.
//!
//! The report is a stable, versioned view of a [`PreparedUpdate`]: relative
//! paths and hashes only, never staging paths. Its `plan_digest` is a SHA-256
//! over everything the update depends on (the target and its artifact, every
//! staged file, the overlay, `.packctlignore`, `state.json`, the version
//! patches and the live content of every path the plan touches), so
//! `packctl update --apply-staged <digest>` can refuse a plan whose inputs
//! drifted since it was reviewed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::profile::ServerProfile;
use crate::core::loader::LoaderReport;
use crate::core::patches::PatchPreview;
use crate::core::planner::{OverlayChangeStatus, PreservedPath};
use crate::core::reserved::IGNORE_FILE;
use crate::core::updater::{
    BlockedReason, FirstUpdateRisk, PreparedUpdate, STATE_REL_PATH, read_live_regular_file,
};
use crate::error::{PackError, Result};
use crate::fs::hashing::{hash_files_parallel, sha256_bytes};
use crate::providers::PackArtifact;

/// Version of the `plan --json` document. Bumped on any incompatible change.
pub const PLAN_SCHEMA_VERSION: u32 = 1;

/// Worker threads used to hash live files for the digest.
const HASH_CONCURRENCY: usize = 8;

/// A file the pack writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileEntry {
    pub path: PathBuf,
    pub sha256: String,
}

/// A file the update deletes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemovedEntry {
    pub path: PathBuf,
    /// True when packctl never installed it (it needs `--force-sync`).
    pub unmanaged: bool,
}

/// An overlay file the update applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverlayEntry {
    pub path: PathBuf,
    pub status: OverlayChangeStatus,
    pub pending: bool,
    pub live_drift: bool,
}

/// The `plan --json` document, schema version [`PLAN_SCHEMA_VERSION`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanReport {
    pub schema_version: u32,
    pub profile: String,
    pub plan_digest: String,
    pub current_version: Option<String>,
    pub current_version_id: Option<String>,
    pub target_version: String,
    pub target_version_id: String,
    pub artifact_id: Option<String>,
    pub artifact_sha1: Option<String>,
    pub artifact_sha256: Option<String>,
    pub minecraft: Option<String>,
    pub loader_changed: bool,
    pub old_loader: Option<LoaderReport>,
    pub new_loader: Option<LoaderReport>,
    pub added: Vec<FileEntry>,
    pub updated: Vec<FileEntry>,
    pub removed: Vec<RemovedEntry>,
    pub overlay: Vec<OverlayEntry>,
    pub preserved: Vec<PreservedPath>,
    pub version_patches: Vec<PatchPreview>,
    pub warnings: Vec<String>,
    pub blocked_reasons: Vec<BlockedReason>,
    pub first_update_risk: Option<FirstUpdateRisk>,
    /// True when applying would change nothing, not even the recorded state.
    pub up_to_date: bool,
    /// True when the prepared pack was kept for `update --apply-staged`.
    pub staged: bool,
}

/// Builds the report for `prepared`, computing its digest against the live
/// server under `server_root`.
pub fn build_report(
    profile: &ServerProfile,
    prepared: &PreparedUpdate,
    staged: bool,
) -> Result<PlanReport> {
    let plan = &prepared.plan;
    let artifact = prepared.prepared.artifact.as_ref();
    let entry = |change: &crate::core::planner::FileChange| FileEntry {
        path: change.rel_path.clone(),
        sha256: change.sha256.clone().unwrap_or_default(),
    };
    Ok(PlanReport {
        schema_version: PLAN_SCHEMA_VERSION,
        profile: profile.name.clone(),
        plan_digest: plan_digest(profile, prepared)?,
        current_version: plan.from_version.clone(),
        current_version_id: plan.from_id.clone(),
        target_version: plan.to_version.clone(),
        target_version_id: plan.to_id.clone(),
        artifact_id: artifact.map(|a| a.id.clone()),
        artifact_sha1: artifact.map(|a| a.sha1.clone()),
        artifact_sha256: artifact.map(|a| a.sha256.clone()),
        minecraft: plan.requirements.as_ref().and_then(|r| r.minecraft.clone()),
        loader_changed: prepared.loader_changed(),
        old_loader: prepared.live_loader.clone(),
        new_loader: prepared.pack_loader.clone(),
        added: plan.additions.iter().map(entry).collect(),
        updated: plan.modifications.iter().map(entry).collect(),
        removed: plan
            .removals
            .iter()
            .map(|change| RemovedEntry {
                path: change.rel_path.clone(),
                unmanaged: plan.unmanaged_removals.contains(&change.rel_path),
            })
            .collect(),
        overlay: plan
            .overlay_changes
            .iter()
            .map(|change| OverlayEntry {
                path: change.rel_path.clone(),
                status: change.status,
                pending: change.pending,
                live_drift: change.live_drift,
            })
            .collect(),
        preserved: plan.preserved.clone(),
        version_patches: plan.version_patches.clone(),
        warnings: plan
            .notices
            .iter()
            .filter(|notice| !notice.verbose_only)
            .map(|notice| notice.message.clone())
            .collect(),
        blocked_reasons: prepared.blocked_reasons(),
        first_update_risk: prepared.first_update_risk(),
        up_to_date: !prepared.needs_state_commit(),
        staged,
    })
}

/// The canonical inputs the digest covers. Field order is the serialization
/// order, and every collection is sorted, so equal inputs hash equally.
#[derive(Serialize)]
struct DigestInput<'a> {
    schema_version: u32,
    target_version: &'a str,
    target_version_id: &'a str,
    artifact: Option<&'a PackArtifact>,
    pack_files: Vec<(String, &'a str, u64)>,
    overlay_files: Vec<(String, &'a str)>,
    state_sha256: Option<String>,
    ignore_sha256: Option<String>,
    added: Vec<(String, Option<&'a str>)>,
    updated: Vec<(String, Option<&'a str>)>,
    removed: Vec<String>,
    unmanaged_removals: Vec<String>,
    unmanaged_overwrites: Vec<String>,
    overlay_changes: Vec<(String, OverlayChangeStatus, bool, bool)>,
    version_patches: &'a [PatchPreview],
    patch_rules: Vec<(String, &'a str, &'a str)>,
    old_loader: Option<&'a LoaderReport>,
    new_loader: Option<&'a LoaderReport>,
    live: BTreeMap<String, Option<String>>,
}

fn key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The plan digest of `prepared` against the live server of `profile` (see
/// the module docs). Hashes the live content of every path the plan touches.
pub fn plan_digest(profile: &ServerProfile, prepared: &PreparedUpdate) -> Result<String> {
    let server_root = &profile.server.root;
    let plan = &prepared.plan;
    let mut pack_files: Vec<(String, &str, u64)> = prepared
        .prepared
        .files
        .iter()
        .map(|f| (key(&f.rel_path), f.sha256.as_str(), f.size))
        .collect();
    pack_files.sort();
    let mut overlay_files: Vec<(String, &str)> = prepared
        .overlay_files
        .iter()
        .map(|f| (key(&f.rel_path), f.sha256.as_str()))
        .collect();
    overlay_files.sort();

    let mut touched: Vec<PathBuf> = plan
        .additions
        .iter()
        .chain(&plan.modifications)
        .chain(&plan.removals)
        .map(|c| c.rel_path.clone())
        .chain(plan.overlay_changes.iter().map(|c| c.rel_path.clone()))
        .chain(plan.version_patches.iter().map(|p| p.path.clone()))
        .collect();
    touched.sort();
    touched.dedup();

    let input = DigestInput {
        schema_version: PLAN_SCHEMA_VERSION,
        target_version: &plan.to_version,
        target_version_id: &plan.to_id,
        artifact: prepared.prepared.artifact.as_ref(),
        pack_files,
        overlay_files,
        state_sha256: file_sha256(server_root, Path::new(STATE_REL_PATH))?,
        ignore_sha256: file_sha256(server_root, Path::new(IGNORE_FILE))?,
        added: change_hashes(&plan.additions),
        updated: change_hashes(&plan.modifications),
        removed: plan.removals.iter().map(|c| key(&c.rel_path)).collect(),
        unmanaged_removals: plan.unmanaged_removals.iter().map(|p| key(p)).collect(),
        unmanaged_overwrites: plan.unmanaged_overwrites.iter().map(|p| key(p)).collect(),
        overlay_changes: plan
            .overlay_changes
            .iter()
            .map(|c| (key(&c.rel_path), c.status, c.pending, c.live_drift))
            .collect(),
        version_patches: &plan.version_patches,
        patch_rules: profile
            .update
            .version_patches
            .iter()
            .map(|r| (key(&r.path), r.pattern.as_str(), r.replacement.as_str()))
            .collect(),
        old_loader: prepared.live_loader.as_ref(),
        new_loader: prepared.pack_loader.as_ref(),
        live: live_hashes(server_root, &touched)?,
    };
    let bytes = serde_json::to_vec(&input)
        .map_err(|error| PackError::Other(format!("serialize plan digest input: {error}")))?;
    Ok(sha256_bytes(&bytes))
}

/// `(path, sha256)` of each change.
fn change_hashes(list: &[crate::core::planner::FileChange]) -> Vec<(String, Option<&str>)> {
    list.iter()
        .map(|c| (key(&c.rel_path), c.sha256.as_deref()))
        .collect()
}

/// The SHA-256 of a small file under the server root, or `None` when absent.
fn file_sha256(server_root: &Path, rel: &Path) -> Result<Option<String>> {
    Ok(read_live_regular_file(server_root, rel)?.map(|bytes| sha256_bytes(&bytes)))
}

/// The live SHA-256 of each path, `None` when nothing is there, and
/// `not-a-file` for a directory or a symlink (never followed).
fn live_hashes(server_root: &Path, paths: &[PathBuf]) -> Result<BTreeMap<String, Option<String>>> {
    let mut out = BTreeMap::new();
    let mut regular = Vec::new();
    for rel in paths {
        let full = crate::fs::paths::safe_join(server_root, rel)?;
        if crate::core::snapshot::reject_symlink_components(server_root, &full).is_err() {
            out.insert(key(rel), Some("not-a-file".to_string()));
            continue;
        }
        match std::fs::symlink_metadata(&full) {
            Ok(metadata) if metadata.is_file() => regular.push(full),
            Ok(_) => {
                out.insert(key(rel), Some("not-a-file".to_string()));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                out.insert(key(rel), None);
            }
            Err(error) => {
                return Err(PackError::io(format!("stat '{}'", full.display()), error));
            }
        }
    }
    for (path, sha256) in hash_files_parallel(&regular, HASH_CONCURRENCY)? {
        let rel = crate::fs::paths::strip_server_root(server_root, &path)?;
        out.insert(key(&rel), Some(sha256));
    }
    Ok(out)
}
