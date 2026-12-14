//! Rollback command.
//!
//! Restores the most recent snapshot, undoing the last packctl change: a file
//! update, or a commit that recorded a new version without changing files
//! (restoring that one reverts only the record). Newer state-refresh
//! snapshots, taken before a commit that kept the recorded version and only
//! rewrote `state.json` bookkeeping, are passed over. The server is stopped
//! before managed files are mutated and restarted afterwards (see design
//! notes "Rollback"), unless `--no-lifecycle` leaves that to the caller.

use std::path::Path;

use crate::controllers::ServerController;
use crate::core::snapshot::{
    Snapshot, list_snapshots, mark_restored, restore_snapshot, rollback_target,
};
use crate::core::state::{InstalledState, StateStore};
use crate::error::{PackError, Result};

/// Restores the latest snapshot of a server profile (see [`rollback_target`]).
pub async fn run(server: Option<&str>, no_lifecycle: bool) -> Result<()> {
    let profile = crate::config::profile::resolve_profile(server)?;
    // Rollback restores local snapshots only; it never builds the pack
    // provider, so it never decrypts an API key.
    let controller = crate::controllers::from_profile(&profile.controller)?;
    let (target, skipped) =
        roll_back(&profile.server.root, controller.as_ref(), no_lifecycle).await?;

    let state = StateStore::at(&profile.server.root)?.load()?;
    outln!("{}", rolled_back_message(&state));
    if let Some(note) = skipped_note(skipped) {
        outln!("{note}");
    }
    outln!("Snapshot: {}", target.dir.display());
    Ok(())
}

/// Restores the rollback target under the server lock and returns it with the number of
/// snapshots passed over. With `no_lifecycle` the controller is never contacted.
async fn roll_back(
    server_root: &Path,
    controller: &dyn ServerController,
    no_lifecycle: bool,
) -> Result<(Snapshot, usize)> {
    let store = StateStore::at(server_root)?;
    let _lock = store.lock()?;

    let snapshots = list_snapshots(server_root)?;
    let Some((target, skipped)) = rollback_target(&snapshots) else {
        return Err(PackError::NotFound(
            "no snapshots to roll back to".to_string(),
        ));
    };

    if !no_lifecycle {
        controller.stop().await?;
    }
    restore_snapshot(server_root, target)?;
    // Marked so the next rollback goes one step further back instead of
    // replaying this one. A failure here must not keep the server down.
    let marked = mark_restored(target);
    if !no_lifecycle {
        controller.start().await?;
    }
    if let Err(error) = marked {
        errln!("warning: could not mark the snapshot as restored: {error}");
    }
    Ok((target.clone(), skipped))
}

/// Explains that newer state-refresh snapshots were passed over.
fn skipped_note(skipped: usize) -> Option<String> {
    match skipped {
        0 => None,
        1 => Some(
            "Passed over 1 newer snapshot that only refreshed the record of the same version."
                .to_string(),
        ),
        n => Some(format!(
            "Passed over {n} newer snapshots that only refreshed the record of the same version."
        )),
    }
}

/// Describes the state a rollback restored.
fn rolled_back_message(state: &InstalledState) -> String {
    match &state.installed_version {
        Some(version) => {
            let id = state.provider_version_id.as_deref().unwrap_or("unknown");
            format!("Rolled back to {version} (id {id})")
        }
        None => "Rolled back to the state before the last packctl change (no version recorded)"
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controllers::ServerStatus;
    use crate::core::snapshot::create_snapshot;
    use crate::core::updater::STATE_REL_PATH;
    use crate::testutil::{FakeController, tree_snapshot, write_files};

    fn version(name: &str) -> InstalledState {
        InstalledState {
            installed_version: Some(name.to_string()),
            ..InstalledState::default()
        }
    }

    /// A server updated from 1.0 to 2.0 (`a.jar` changed, `b.jar` added) with its snapshot.
    fn updated_server() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = StateStore::at(root).unwrap();
        store.save(&version("1.0")).unwrap();
        write_files(root, &[("mods/a.jar", b"old")]);
        create_snapshot(
            root,
            &[&root.join("mods/a.jar"), &root.join(STATE_REL_PATH)],
            &["mods/a.jar", "mods/b.jar", STATE_REL_PATH],
        )
        .unwrap();
        write_files(root, &[("mods/a.jar", b"new"), ("mods/b.jar", b"added")]);
        store.save(&version("2.0")).unwrap();
        dir
    }

    fn assert_restored(root: &Path) {
        assert_eq!(
            tree_snapshot(&root.join("mods")),
            vec![("a.jar".to_string(), b"old".to_vec())]
        );
        let state = StateStore::at(root).unwrap().load().unwrap();
        assert_eq!(state.installed_version.as_deref(), Some("1.0"));
    }

    #[tokio::test]
    async fn no_lifecycle_restores_without_touching_a_running_controller() {
        let dir = updated_server();
        let controller = FakeController::new();
        roll_back(dir.path(), &controller, true).await.unwrap();
        assert_restored(dir.path());
        assert_eq!(controller.status_queries(), 0);
        assert!(controller.log().is_empty());
        assert_eq!(controller.status_value(), ServerStatus::Running);
        let again = roll_back(dir.path(), &controller, true).await;
        assert!(matches!(again, Err(PackError::NotFound(_))));
    }

    #[tokio::test]
    async fn rollback_stops_and_starts_the_server_by_default() {
        let dir = updated_server();
        let controller = FakeController::new();
        roll_back(dir.path(), &controller, false).await.unwrap();
        assert_restored(dir.path());
        assert_eq!(controller.log(), ["stop", "start"]);
    }

    #[test]
    fn rolled_back_message_names_the_version_or_says_none_was_recorded() {
        let state = InstalledState {
            installed_version: Some("4.11".to_string()),
            provider_version_id: Some("11".to_string()),
            ..InstalledState::default()
        };
        assert_eq!(rolled_back_message(&state), "Rolled back to 4.11 (id 11)");
        assert_eq!(
            rolled_back_message(&InstalledState::default()),
            "Rolled back to the state before the last packctl change (no version recorded)"
        );
    }

    #[test]
    fn skipped_note_only_appears_when_snapshots_were_passed_over() {
        assert_eq!(skipped_note(0), None);
        assert_eq!(
            skipped_note(1).as_deref(),
            Some(
                "Passed over 1 newer snapshot that only refreshed the record of the same version."
            )
        );
        assert_eq!(
            skipped_note(2).as_deref(),
            Some(
                "Passed over 2 newer snapshots that only refreshed the record of the same version."
            )
        );
    }
}
