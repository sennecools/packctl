//! Declarative version patches (`[[version_patches]]` in a profile).
//!
//! A version patch rewrites the parts of one server file that a regular
//! expression matches, after the pack and the overlay were applied, so a
//! file that only needs the pack version in it (a MOTD, a server list
//! description) does not have to be kept as a stale overlay copy:
//!
//! ```toml
//! [[version_patches]]
//! path = "config/MiniMOTD/main.conf"
//! pattern = 'ATM10 v[0-9.]+'
//! replacement = "ATM10 v{version}"
//! ```
//!
//! Only the matched bytes change; everything else in the file (comments,
//! line endings, encoding) is kept byte for byte. The replacement may use
//! `{version}` (the version number, such as `5.2`), `{version_name}` (the
//! full version name) and `{version_id}` (the provider's id), and the
//! regex's own `$1` / `${name}` capture groups. The pattern should match its
//! own output so the next update can replace the version again.
//!
//! A patch is the one way packctl edits a file `.packctlignore` protects:
//! the patch names the file explicitly and changes only what it matches. A
//! file the overlay provides is never patched; the overlay copy is the
//! user's file.

use std::path::{Path, PathBuf};

use regex::bytes::Regex;
use serde::{Deserialize, Serialize};

use crate::core::reserved::{IGNORE_FILE, STATE_DIR};
use crate::error::{PackError, Result};
use crate::fs::hashing::sha256_bytes;
use crate::fs::paths::{normalize_relative, safe_join};
use crate::providers::PackVersion;

/// One validated `[[version_patches]]` entry.
#[derive(Debug, Clone)]
pub struct VersionPatch {
    /// The file to patch, relative to the server root.
    pub path: PathBuf,
    pub pattern: Regex,
    /// The replacement template, before placeholders are filled in.
    pub replacement: String,
}

impl PartialEq for VersionPatch {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
            && self.pattern.as_str() == other.pattern.as_str()
            && self.replacement == other.replacement
    }
}

impl Eq for VersionPatch {}

impl VersionPatch {
    /// Validates a patch as written in a profile.
    ///
    /// The path must be a safe relative path outside packctl's own files,
    /// and the pattern must compile and must not match the empty string
    /// (it would insert the replacement between every byte).
    pub fn new(path: &str, pattern: &str, replacement: &str) -> Result<Self> {
        let rel = normalize_relative(Path::new(path)).map_err(|error| {
            PackError::Config(format!(
                "version patch path '{path}' is not allowed: {error}"
            ))
        })?;
        let first = rel
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        if first == STATE_DIR
            || first == IGNORE_FILE
            || first == crate::config::profile::LOCAL_PROFILE
        {
            return Err(PackError::Config(format!(
                "version patch path '{path}' points at packctl's own files"
            )));
        }
        if pattern.is_empty() {
            return Err(PackError::Config(format!(
                "version patch for '{path}' has an empty pattern"
            )));
        }
        let regex = Regex::new(pattern).map_err(|error| {
            PackError::Config(format!(
                "version patch for '{path}' has an invalid pattern: {error}"
            ))
        })?;
        if regex.is_match(b"") {
            return Err(PackError::Config(format!(
                "version patch pattern '{pattern}' for '{path}' matches the empty string"
            )));
        }
        Ok(VersionPatch {
            path: rel,
            pattern: regex,
            replacement: replacement.to_string(),
        })
    }

    /// The replacement with the placeholders filled in, ready for
    /// [`Regex::replace_all`] (a `$` in a value is escaped).
    fn expanded_replacement(&self, values: &VersionValues) -> String {
        let escape = |value: &str| value.replace('$', "$$");
        self.replacement
            .replace("{version_name}", &escape(&values.name))
            .replace("{version_id}", &escape(&values.id))
            .replace("{version}", &escape(&values.number))
    }
}

/// The values a replacement template can use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionValues {
    /// `{version}`: the version number.
    pub number: String,
    /// `{version_name}`.
    pub name: String,
    /// `{version_id}`.
    pub id: String,
}

impl VersionValues {
    pub fn for_version(version: &PackVersion) -> Self {
        VersionValues {
            number: version_number(version),
            name: version.name.clone(),
            id: version.id.clone(),
        }
    }
}

/// The version number of a pack version: the provider's own number when it
/// keeps one, otherwise the last dotted number in the name
/// (`All the Mods 10-5.2` gives `5.2`), otherwise the last plain number,
/// otherwise the whole name.
pub fn version_number(version: &PackVersion) -> String {
    if let Some(number) = version
        .number
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        return number.to_string();
    }
    let name = version.name.trim();
    let dotted = regex::Regex::new(r"\d+(?:\.\d+)+").expect("static regex");
    if let Some(found) = dotted.find_iter(name).last() {
        return found.as_str().to_string();
    }
    let plain = regex::Regex::new(r"\d+").expect("static regex");
    match plain.find_iter(name).last() {
        Some(found) => found.as_str().to_string(),
        None => name.to_string(),
    }
}

/// Applies `patches` in order to `content`; returns the result and the
/// number of matches.
pub fn patch_bytes(
    content: &[u8],
    patches: &[&VersionPatch],
    values: &VersionValues,
) -> (Vec<u8>, usize) {
    let mut current = content.to_vec();
    let mut matches = 0;
    for patch in patches {
        matches += patch.pattern.find_iter(&current).count();
        let replacement = patch.expanded_replacement(values);
        current = patch
            .pattern
            .replace_all(&current, replacement.as_bytes())
            .into_owned();
    }
    (current, matches)
}

/// Which content a patch was previewed against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchBase {
    /// The staged pack file the update writes.
    Pack,
    /// The file already on the server.
    Live,
    /// The overlay provides the file; it is not patched.
    Overlay,
    /// The file will not exist after the update.
    Missing,
}

/// What a patch does to its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchOutcome {
    /// The file changes.
    Patch,
    /// The pattern matches but the file already has the new text.
    UpToDate,
    /// The pattern matches nothing.
    NoMatch,
    /// Not patched (see [`PatchBase::Overlay`] and [`PatchBase::Missing`]).
    Skipped,
}

/// The planned effect of the patches on one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchPreview {
    pub path: PathBuf,
    pub base: PatchBase,
    pub outcome: PatchOutcome,
    pub matches: usize,
    /// The content the patch starts from, when there is one.
    pub base_sha256: Option<String>,
    /// The content after patching, when the file is patched or up to date.
    pub sha256: Option<String>,
}

impl PatchPreview {
    /// The warning for a patch that does nothing, if any.
    pub fn warning(&self) -> Option<String> {
        let path = self.path.display();
        match (self.base, self.outcome) {
            (PatchBase::Overlay, _) => Some(format!(
                "Version patch skipped\n  {path} comes from the overlay; packctl does not patch overlay files.\n  Remove the overlay copy so the patch applies, or edit the overlay copy instead."
            )),
            (PatchBase::Missing, _) => Some(format!(
                "Version patch skipped\n  {path} does not exist after the update."
            )),
            (_, PatchOutcome::NoMatch) => Some(format!(
                "Version patch matched nothing\n  The pattern for {path} did not match; the file is left as it is."
            )),
            _ => None,
        }
    }
}

/// The patches grouped per file, in profile order.
pub fn patches_by_path(patches: &[VersionPatch]) -> Vec<(PathBuf, Vec<&VersionPatch>)> {
    let mut grouped: Vec<(PathBuf, Vec<&VersionPatch>)> = Vec::new();
    for patch in patches {
        match grouped.iter_mut().find(|(path, _)| *path == patch.path) {
            Some((_, list)) => list.push(patch),
            None => grouped.push((patch.path.clone(), vec![patch])),
        }
    }
    grouped
}

/// Previews the patches for one file against `base` content.
pub fn preview(
    path: &Path,
    base: PatchBase,
    content: Option<&[u8]>,
    patches: &[&VersionPatch],
    values: &VersionValues,
) -> PatchPreview {
    let skipped = |base| PatchPreview {
        path: path.to_path_buf(),
        base,
        outcome: PatchOutcome::Skipped,
        matches: 0,
        base_sha256: content.map(sha256_bytes),
        sha256: None,
    };
    let content = match (base, content) {
        (PatchBase::Pack | PatchBase::Live, Some(content)) => content,
        (PatchBase::Overlay, _) => return skipped(PatchBase::Overlay),
        _ => return skipped(PatchBase::Missing),
    };
    let (patched, matches) = patch_bytes(content, patches, values);
    let outcome = if matches == 0 {
        PatchOutcome::NoMatch
    } else if patched == content {
        PatchOutcome::UpToDate
    } else {
        PatchOutcome::Patch
    };
    PatchPreview {
        path: path.to_path_buf(),
        base,
        outcome,
        matches,
        base_sha256: Some(sha256_bytes(content)),
        sha256: (matches > 0).then(|| sha256_bytes(&patched)),
    }
}

/// Patches one file on the server in place and returns its final SHA-256,
/// or `None` when the file does not exist.
///
/// The file is read again (a mod may have rewritten it while the server
/// stopped) and rewritten in place, keeping its owner and mode, only when
/// the content changes.
pub fn apply_to_live(
    server_root: &Path,
    path: &Path,
    patches: &[&VersionPatch],
    values: &VersionValues,
) -> Result<Option<String>> {
    let target = safe_join(server_root, path)?;
    crate::core::snapshot::reject_symlink_components(server_root, &target)?;
    let content = match std::fs::read(&target) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(PackError::io(
                format!("read '{}' for a version patch", target.display()),
                error,
            ));
        }
    };
    let (patched, _) = patch_bytes(&content, patches, values);
    if patched != content {
        std::fs::write(&target, &patched).map_err(|error| {
            PackError::io(
                format!("write version patch to '{}'", target.display()),
                error,
            )
        })?;
    }
    Ok(Some(sha256_bytes(&patched)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values() -> VersionValues {
        VersionValues {
            number: "5.2".to_string(),
            name: "All the Mods 10-5.2".to_string(),
            id: "12345".to_string(),
        }
    }

    fn version(name: &str, number: Option<&str>) -> PackVersion {
        PackVersion {
            id: "1".to_string(),
            name: name.to_string(),
            number: number.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn version_number_prefers_provider_number_then_last_dotted_number() {
        assert_eq!(version_number(&version("x", Some("2.0.1"))), "2.0.1");
        assert_eq!(version_number(&version("All the Mods 10-5.2", None)), "5.2");
        assert_eq!(
            version_number(&version("ATM10-1.21.1-5.2.1", None)),
            "5.2.1"
        );
        assert_eq!(version_number(&version("ServerFiles-8.0", None)), "8.0");
        assert_eq!(version_number(&version("Release 3 build 7", None)), "7");
        assert_eq!(version_number(&version("latest", None)), "latest");
    }

    #[test]
    fn patch_replaces_only_matches_and_keeps_formatting() {
        let patch = VersionPatch::new(
            "config/MiniMOTD/main.conf",
            r"ATM10 v[0-9.]+",
            "ATM10 v{version}",
        )
        .unwrap();
        let content = b"# keep me\r\nmotd = \"<gold>ATM10 v5.1</gold>\"\r\n\xff raw\r\n";
        let (out, matches) = patch_bytes(content, &[&patch], &values());
        assert_eq!(matches, 1);
        assert_eq!(
            out,
            b"# keep me\r\nmotd = \"<gold>ATM10 v5.2</gold>\"\r\n\xff raw\r\n".to_vec()
        );
        let (again, matches) = patch_bytes(&out, &[&patch], &values());
        assert_eq!((again, matches), (out.clone(), 1), "patching is repeatable");
    }

    #[test]
    fn replacement_supports_all_placeholders_and_capture_groups() {
        let patch = VersionPatch::new(
            "a.txt",
            r"(name|id|ver)=\S+",
            "${1}={version_name}|{version_id}|{version}",
        )
        .unwrap();
        let (out, _) = patch_bytes(b"ver=old", &[&patch], &values());
        assert_eq!(out, b"ver=All the Mods 10-5.2|12345|5.2".to_vec());
    }

    #[test]
    fn dollar_in_a_version_value_is_literal() {
        let patch = VersionPatch::new("a.txt", "v=.*", "v={version}").unwrap();
        let mut values = values();
        values.number = "$1x".to_string();
        let (out, _) = patch_bytes(b"v=1", &[&patch], &values);
        assert_eq!(out, b"v=$1x".to_vec());
    }

    #[test]
    fn invalid_patches_are_rejected() {
        assert!(VersionPatch::new("a.txt", "(", "x").is_err(), "bad regex");
        assert!(
            VersionPatch::new("a.txt", "", "x").is_err(),
            "empty pattern"
        );
        assert!(
            VersionPatch::new("a.txt", "[0-9]*", "x").is_err(),
            "empty match"
        );
        assert!(
            VersionPatch::new("../a.txt", "a", "x").is_err(),
            "traversal"
        );
        assert!(
            VersionPatch::new("/etc/motd", "a", "x").is_err(),
            "absolute"
        );
        assert!(VersionPatch::new(".packctl/state.json", "a", "x").is_err());
        assert!(VersionPatch::new(".packctlignore", "a", "x").is_err());
        assert!(VersionPatch::new(".packctl.toml", "a", "x").is_err());
        assert!(VersionPatch::new("config/ok.conf", "v[0-9]+", "v{version}").is_ok());
    }

    #[test]
    fn preview_reports_outcomes() {
        let patch = VersionPatch::new("a.txt", r"v[0-9.]+", "v{version}").unwrap();
        let p = |base, content: Option<&[u8]>| {
            preview(Path::new("a.txt"), base, content, &[&patch], &values())
        };
        assert_eq!(
            p(PatchBase::Live, Some(b"v5.1")).outcome,
            PatchOutcome::Patch
        );
        assert_eq!(
            p(PatchBase::Pack, Some(b"v5.2")).outcome,
            PatchOutcome::UpToDate
        );
        let none = p(PatchBase::Live, Some(b"nothing"));
        assert_eq!(none.outcome, PatchOutcome::NoMatch);
        assert!(none.warning().is_some());
        let overlay = p(PatchBase::Overlay, Some(b"v1"));
        assert_eq!(
            (overlay.base, overlay.outcome),
            (PatchBase::Overlay, PatchOutcome::Skipped)
        );
        assert!(overlay.warning().unwrap().contains("overlay"));
        assert_eq!(p(PatchBase::Live, None).base, PatchBase::Missing);
        let patched = p(PatchBase::Live, Some(b"v5.1"));
        assert_eq!(patched.sha256, Some(sha256_bytes(b"v5.2")));
        assert_eq!(patched.base_sha256, Some(sha256_bytes(b"v5.1")));
    }

    #[test]
    fn apply_to_live_rewrites_only_when_changed() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("config")).unwrap();
        std::fs::write(tmp.path().join("config/m.conf"), "x v5.1 y\n").unwrap();
        let patch = VersionPatch::new("config/m.conf", r"v[0-9.]+", "v{version}").unwrap();
        let sha = apply_to_live(tmp.path(), Path::new("config/m.conf"), &[&patch], &values())
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("config/m.conf")).unwrap(),
            "x v5.2 y\n"
        );
        assert_eq!(sha, sha256_bytes(b"x v5.2 y\n"));
        assert_eq!(
            apply_to_live(tmp.path(), Path::new("missing.conf"), &[&patch], &values()).unwrap(),
            None
        );
    }

    #[test]
    fn patches_are_grouped_per_file_in_order() {
        let a1 = VersionPatch::new("a", "x", "1").unwrap();
        let b = VersionPatch::new("b", "x", "2").unwrap();
        let a2 = VersionPatch::new("a", "y", "3").unwrap();
        let all = [a1, b, a2];
        let grouped = patches_by_path(&all);
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].0, PathBuf::from("a"));
        assert_eq!(grouped[0].1.len(), 2);
        assert_eq!(grouped[0].1[1].replacement, "3");
    }
}
