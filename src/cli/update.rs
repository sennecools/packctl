//! `packctl update` — apply an update to a server.

use std::io::IsTerminal;

use crate::cli::prompt::{dialoguer_error, require_tty};
use crate::core::staged::remove_stage;
use crate::core::updater::{
    BLOCKED_FIRST_UPDATE, BLOCKED_FORCE_SYNC, BLOCKED_LOADER, ExecuteOptions, PreparedUpdate,
    UpdateOutcome, Updater,
};
use crate::error::{PackError, Result};
use crate::providers::VersionSelector;

/// Command-line switches for `packctl update` and `update --apply-staged`.
#[derive(Debug, Clone, Copy, Default)]
pub struct UpdateFlags {
    /// Never prompt; fail where confirmation would be required.
    pub non_interactive: bool,
    /// Print the full file-level plan.
    pub verbose: bool,
    /// Apply even when the plan deletes files packctl never installed or
    /// overwrites live files changed outside packctl.
    pub force_sync: bool,
    /// Unattended runs: accept another or a newer mod loader.
    pub allow_loader_change: bool,
    /// The server is already stopped and something else starts it again.
    pub no_lifecycle: bool,
    /// Print the result as JSON; never prompts.
    pub json: bool,
}

/// Prepares, previews, confirms, and applies an update; `--json` runs it unattended.
pub async fn run(server: Option<&str>, version: Option<&str>, flags: UpdateFlags) -> Result<()> {
    let profile = crate::config::profile::resolve_profile(server)?;
    let updater = Updater::from_profile(&profile)?;

    let non_interactive = flags.non_interactive || flags.json;
    let selector = select_version(&updater, version, non_interactive).await?;

    let prepared = updater.prepare_update(&selector).await?;
    if flags.json {
        let target = &prepared.plan.to_version;
        refuse_blocked(&prepared, flags, &format!("the update to {target}"))?;
        let digest = crate::core::report::plan_digest(&profile, &prepared)?;
        let outcome = updater
            .execute(&prepared, &execute_options(server, flags))
            .await?;
        outln!("{}", outcome_json(&digest, target, &outcome)?);
        return Ok(());
    }
    out!(
        "{}",
        crate::cli::plan::render_plan(&profile, &prepared, server, flags.verbose)
    );

    if !prepared.needs_state_commit() {
        outln!("Already up to date ({}).", prepared.plan.to_version);
        return Ok(());
    }

    if prepared.plan.is_empty() {
        // The server already matches the target; only the record changes,
        // so there is nothing to confirm.
        updater
            .execute(&prepared, &execute_options(server, flags))
            .await?;
        outln!("Recorded {}; no file changes.", prepared.plan.to_version);
        return Ok(());
    }

    let mut force_sync = flags.force_sync;
    if prepared.needs_force_sync() && !force_sync && !flags.non_interactive {
        require_terminal(FORCE_SYNC_FLAGS)?;
        let confirmed = dialoguer::Confirm::new()
            .with_prompt("Delete or overwrite the files listed above anyway?")
            .default(false)
            .interact()
            .map_err(|err| dialoguer_error("read force-sync confirmation", err))?;
        if !confirmed {
            outln!("Aborted.");
            return Ok(());
        }
        force_sync = true;
    }

    if !flags.non_interactive {
        // A plan that needs --force-sync has it by now (flag or prompt), so
        // --non-interactive alone is enough here.
        require_terminal(APPLY_FLAGS)?;
        let confirmed = dialoguer::Confirm::new()
            .with_prompt("Apply update?")
            .interact()
            .map_err(|err| dialoguer_error("read update confirmation", err))?;
        if !confirmed {
            outln!("Aborted.");
            return Ok(());
        }
    }

    let options = UpdateFlags {
        force_sync,
        ..flags
    };
    let outcome = updater
        .execute(&prepared, &execute_options(server, options))
        .await?;
    out!("{}", success_summary(&outcome));
    Ok(())
}

/// The execute options for the server the user named.
fn execute_options(server: Option<&str>, flags: UpdateFlags) -> ExecuteOptions {
    ExecuteOptions {
        force_sync: flags.force_sync,
        adopt_command: Some(crate::cli::adopt::adopt_command(server)),
        no_lifecycle: flags.no_lifecycle,
    }
}

/// Refuses an unattended update blocked for a reason no given switch lifts.
fn refuse_blocked(prepared: &PreparedUpdate, flags: UpdateFlags, what: &str) -> Result<()> {
    let blocked: Vec<String> = prepared
        .blocked_reasons()
        .into_iter()
        .filter(|reason| match reason.code.as_str() {
            BLOCKED_FORCE_SYNC | BLOCKED_FIRST_UPDATE => !flags.force_sync,
            BLOCKED_LOADER => !flags.allow_loader_change,
            _ => true,
        })
        .map(|reason| format!("  {}: {}", reason.code, reason.message))
        .collect();
    if blocked.is_empty() {
        return Ok(());
    }
    Err(PackError::Blocked(format!(
        "{what} is blocked; nothing was changed:\n{}",
        blocked.join("\n")
    )))
}

/// Applies the plan `packctl plan --stage-only` kept under `digest`, without
/// prompting. Refuses when the server, overlay, ignore rules or state
/// changed since (exit 4), or when the plan is blocked and the matching
/// switch was not given (exit 5).
pub async fn run_staged(server: Option<&str>, digest: &str, flags: UpdateFlags) -> Result<()> {
    let profile = crate::config::profile::resolve_profile(server)?;
    let updater = Updater::from_profile(&profile)?;
    let prepared = updater.prepare_staged(digest)?;
    refuse_blocked(&prepared, flags, &format!("staged plan {digest}"))?;

    if !flags.json {
        out!(
            "{}",
            crate::cli::plan::render_plan(&profile, &prepared, server, flags.verbose)
        );
    }
    let outcome = updater
        .execute(&prepared, &execute_options(server, flags))
        .await?;
    remove_stage(&profile.server.root, digest)?;

    if flags.json {
        outln!(
            "{}",
            outcome_json(digest, &prepared.plan.to_version, &outcome)?
        );
    } else if outcome.committed || outcome.snapshot.is_some() {
        out!("{}", success_summary(&outcome));
    } else {
        outln!("Already up to date ({}).", prepared.plan.to_version);
    }
    Ok(())
}

/// The `update --json` result, with or without `--apply-staged`.
fn outcome_json(digest: &str, target: &str, outcome: &UpdateOutcome) -> Result<String> {
    #[derive(serde::Serialize)]
    struct Outcome<'a> {
        schema_version: u32,
        plan_digest: &'a str,
        target_version: &'a str,
        committed: bool,
        upstream_writes: usize,
        overlay_copied: usize,
        patched: usize,
        snapshot: Option<&'a std::path::Path>,
        pruned_snapshots: &'a [std::path::PathBuf],
        prune_error: Option<&'a str>,
    }
    serde_json::to_string_pretty(&Outcome {
        schema_version: crate::core::report::PLAN_SCHEMA_VERSION,
        plan_digest: digest,
        target_version: target,
        committed: outcome.committed,
        upstream_writes: outcome.upstream_writes,
        overlay_copied: outcome.overlay_copied,
        patched: outcome.patched,
        snapshot: outcome.snapshot.as_ref().map(|s| s.dir.as_path()),
        pruned_snapshots: &outcome.pruned_snapshots,
        prune_error: outcome.prune_error.as_deref(),
    })
    .map_err(|err| PackError::Parse(format!("failed to serialize the result: {err}")))
}

/// Switches that apply an ordinary plan without prompting.
const APPLY_FLAGS: &str = "--non-interactive";

/// Switches that apply a plan needing `--force-sync` without prompting;
/// `execute` refuses such a plan under `--non-interactive` alone.
const FORCE_SYNC_FLAGS: &str = "--non-interactive --force-sync";

/// Confirmation prompts need a terminal.
///
/// `flags` names the switches that skip the prompt, so the hint never points
/// at a command line that `execute` would then refuse.
fn require_terminal(flags: &str) -> Result<()> {
    require_tty(&apply_hint(flags))
}

/// How to apply without a confirmation prompt.
fn apply_hint(flags: &str) -> String {
    format!("pass {flags} to apply without confirmation")
}

/// The error for a confirmation prompt without a terminal.
#[cfg(test)]
fn not_a_terminal_error(flags: &str) -> PackError {
    crate::cli::prompt::not_a_tty_error(&apply_hint(flags))
}

/// Resolves the target [`VersionSelector`] from the requested version and the
/// terminal state.
///
/// An explicit version always wins and is matched loosely (id, name, or a
/// unique part of a name). Without one, non-interactive runs use the latest
/// version; interactive runs offer a numbered menu with a leading "(latest)"
/// convenience option, resolved by id.
async fn select_version(
    updater: &Updater,
    version: Option<&str>,
    non_interactive: bool,
) -> Result<VersionSelector> {
    if let Some(version) = version {
        return Ok(VersionSelector::Query(version.to_string()));
    }

    if non_interactive || !std::io::stdin().is_terminal() {
        return Ok(VersionSelector::Latest);
    }

    let versions = updater.provider.list_versions(&updater.pack_ref()).await?;
    if versions.is_empty() {
        return Err(PackError::Provider(format!(
            "no versions available for server '{}'",
            updater.profile.name
        )));
    }

    let mut items: Vec<String> = Vec::with_capacity(versions.len() + 1);
    items.push("(latest)".to_string());
    items.extend(versions.iter().map(|version| version.name.clone()));

    let chosen = dialoguer::Select::new()
        .with_prompt("Select a version")
        .items(&items)
        .interact()
        .map_err(|err| dialoguer_error("select a version", err))?;

    if chosen == 0 {
        Ok(VersionSelector::Latest)
    } else {
        Ok(VersionSelector::Id(versions[chosen - 1].id.clone()))
    }
}

/// Renders the success report after an update was applied.
fn success_summary(outcome: &UpdateOutcome) -> String {
    let mut lines = if outcome.committed {
        vec!["Update applied and committed.".to_string()]
    } else {
        vec!["Update applied (state not committed).".to_string()]
    };
    lines.push(format!(
        "  upstream: {} files written",
        outcome.upstream_writes
    ));
    lines.push(format!(
        "  overlay: {} files copied",
        outcome.overlay_copied
    ));
    if outcome.patched > 0 {
        lines.push(format!("  version patches: {} files", outcome.patched));
    }
    if let Some(snapshot) = &outcome.snapshot {
        lines.push("Rollback snapshot:".to_string());
        lines.push(format!("  {}", snapshot.dir.display()));
    }
    if !outcome.pruned_snapshots.is_empty() {
        lines.push(format!(
            "Pruned {} old snapshot(s) to keep max_snapshots.",
            outcome.pruned_snapshots.len()
        ));
    }
    if let Some(error) = &outcome.prune_error {
        lines.push(format!("Warning: pruning old snapshots failed: {error}"));
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use chrono::Utc;

    use super::*;
    use crate::core::snapshot::{Snapshot, SnapshotManifest};

    fn snapshot() -> Snapshot {
        let created = Utc::now();
        Snapshot {
            dir: PathBuf::from("/srv/.packctl/snapshots/2026-08-14T22-41-10Z"),
            created,
            manifest: SnapshotManifest {
                created,
                files: HashMap::new(),
                tracked_paths: Vec::new(),
                state_refresh: false,
                restored: None,
            },
        }
    }

    #[test]
    fn success_summary_reports_counts_and_snapshot() {
        let outcome = UpdateOutcome {
            upstream_writes: 2,
            overlay_copied: 1,
            snapshot: Some(snapshot()),
            committed: true,
            ..UpdateOutcome::default()
        };

        let summary = success_summary(&outcome);

        assert!(summary.contains("Update applied and committed."));
        assert!(summary.contains("  upstream: 2 files written"));
        assert!(summary.contains("  overlay: 1 files copied"));
        assert!(summary.contains("Rollback snapshot:"));
        assert!(
            summary.contains("/srv/.packctl/snapshots/2026-08-14T22-41-10Z"),
            "summary: {summary}"
        );
    }

    #[test]
    fn success_summary_omits_snapshot_when_absent() {
        let outcome = UpdateOutcome::default();

        let summary = success_summary(&outcome);

        assert!(summary.contains("Update applied (state not committed)."));
        assert!(!summary.contains("Rollback snapshot:"));
    }

    #[test]
    fn not_a_terminal_hint_names_force_sync_when_the_plan_needs_it() {
        let ordinary = not_a_terminal_error(APPLY_FLAGS).to_string();
        assert!(
            ordinary.contains("pass --non-interactive to apply"),
            "{ordinary}"
        );
        assert!(!ordinary.contains("--force-sync"), "{ordinary}");

        let forced = not_a_terminal_error(FORCE_SYNC_FLAGS).to_string();
        assert!(
            forced.contains("pass --non-interactive --force-sync to apply"),
            "{forced}"
        );
    }
}
