//! Detecting the mod loader installed in a server root.
//!
//! packctl does not install mod loaders. When a pack declares the loader it
//! needs, the plan compares it with what the server has, so a mismatch is
//! visible before the server is restarted on the wrong loader.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::SystemTime;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::core::planner::PlanNotice;
use crate::providers::{LoaderKind, PackRequirements, PreparedPack};

/// A loader found in a server root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedLoader {
    pub kind: LoaderKind,
    /// The installed version, when the server layout shows it.
    pub version: Option<String>,
}

impl DetectedLoader {
    /// `NeoForge 21.1.77`, or `Fabric (unknown version)`.
    pub fn describe(&self) -> String {
        match &self.version {
            Some(version) => format!("{} {version}", self.kind),
            None => format!("{} (unknown version)", self.kind),
        }
    }
}

/// Where a loader was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoaderSource {
    /// AMP's `MinecraftModule.kvp` next to the server root.
    AmpConfig,
    /// A launch or start script (`run.sh`, `startserver.sh`, ...).
    Script,
    /// `variables.txt` or `server-setup-config.yaml` of a server pack.
    PackConfig,
    /// A loader version folder under `libraries/`.
    Libraries,
    /// A loader installer jar shipped by a server pack.
    Installer,
    /// A loader launch jar or folder (no version).
    LaunchJar,
    /// The pack's own manifest (a Modrinth index).
    PackManifest,
}

/// A loader with where it was found, as `plan --json` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoaderReport {
    pub kind: LoaderKind,
    pub version: Option<String>,
    pub source: LoaderSource,
}

impl LoaderReport {
    fn new(kind: LoaderKind, version: Option<String>, source: LoaderSource) -> Self {
        LoaderReport {
            kind,
            version: version.filter(|v| !v.is_empty()),
            source,
        }
    }

    pub fn detected(&self) -> DetectedLoader {
        DetectedLoader {
            kind: self.kind,
            version: self.version.clone(),
        }
    }

    /// True when `self` (the target) differs from `live`: another loader, or
    /// the same loader at another known version.
    pub fn differs_from(&self, live: &LoaderReport) -> bool {
        self.kind != live.kind
            || matches!((&self.version, &live.version), (Some(a), Some(b)) if a != b)
    }

    /// True when the server needs another loader, or a newer version of its
    /// loader, before it can run the target. An older target version is
    /// not an upgrade: loaders run packs built for older patch releases.
    pub fn needs_upgrade_from(&self, live: &LoaderReport) -> bool {
        if self.kind != live.kind {
            return true;
        }
        match (&self.version, &live.version) {
            (Some(target), Some(installed)) => {
                compare_versions(target, installed) == std::cmp::Ordering::Greater
            }
            _ => false,
        }
    }
}

/// Compares dotted versions numerically segment by segment; a non-numeric
/// segment compares as text.
pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let split = |v: &str| -> Vec<String> {
        v.split(['.', '-', '+'])
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let (a, b) = (split(a), split(b));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i), b.get(i));
        let ordering = match (x, y) {
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => match (x.parse::<u64>(), y.parse::<u64>()) {
                (Ok(x), Ok(y)) => x.cmp(&y),
                _ => x.cmp(y),
            },
            (None, None) => std::cmp::Ordering::Equal,
        };
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    std::cmp::Ordering::Equal
}

/// Largest script or config file read while looking for a loader.
const MAX_SCRIPT_BYTES: u64 = 1024 * 1024;

/// Launch scripts that name the loader version the server runs.
const LIVE_SCRIPTS: &[&str] = &["run.sh", "run.bat"];

/// Server-pack files that name the loader the pack needs, in trust order.
const PACK_SCRIPTS: &[&str] = &[
    "variables.txt",
    "server-setup-config.yaml",
    "startserver.sh",
    "start.sh",
    "startserver.bat",
    "start.bat",
    "run.sh",
    "run.bat",
];

/// Finds the loader the server in `server_root` runs.
///
/// In order: AMP's instance config next to the server root (AMP launches the
/// loader it is set to), the version `run.sh`/`run.bat` launches, then the
/// library folders and launch jars [`detect_installed_loader`] knows.
pub fn detect_live_loader(server_root: &Path) -> Option<LoaderReport> {
    if let Some(found) = server_root
        .parent()
        .and_then(|parent| read_small(&parent.join("MinecraftModule.kvp")))
        .and_then(|kvp| parse_amp_kvp(&kvp))
    {
        return Some(found);
    }
    for script in LIVE_SCRIPTS {
        if let Some((kind, version)) =
            read_small(&server_root.join(script)).and_then(|text| parse_library_reference(&text))
        {
            return Some(LoaderReport::new(kind, Some(version), LoaderSource::Script));
        }
    }
    detect_installed_loader(server_root).map(|found| {
        let source = if found.version.is_some() {
            LoaderSource::Libraries
        } else {
            LoaderSource::LaunchJar
        };
        LoaderReport::new(found.kind, found.version, source)
    })
}

/// Finds the loader a prepared pack needs.
///
/// In order: the provider's requirements (a Modrinth index), the server
/// pack's `variables.txt`, `server-setup-config.yaml` and start scripts,
/// its loader installer jar, then loader folders it ships under
/// `libraries/`.
pub fn detect_pack_loader(prepared: &PreparedPack) -> Option<LoaderReport> {
    if let Some(loader) = prepared
        .requirements
        .as_ref()
        .and_then(|r| r.loader.as_ref())
    {
        return Some(LoaderReport::new(
            loader.kind,
            Some(loader.version.clone()),
            LoaderSource::PackManifest,
        ));
    }
    let top_level: Vec<String> = prepared
        .files
        .iter()
        .filter(|file| file.rel_path.components().count() == 1)
        .filter_map(|file| file.rel_path.to_str().map(str::to_string))
        .collect();
    for script in PACK_SCRIPTS {
        if !top_level.iter().any(|name| name == script) {
            continue;
        }
        let Some(text) = read_small(&prepared.root.join(script)) else {
            continue;
        };
        let found = match *script {
            "variables.txt" => parse_variables(&text),
            "server-setup-config.yaml" => parse_server_starter(&text),
            _ => parse_script_variables(&text).or_else(|| parse_library_reference(&text)),
        };
        if let Some((kind, version)) = found {
            let source = if script.ends_with(".txt") || script.ends_with(".yaml") {
                LoaderSource::PackConfig
            } else {
                LoaderSource::Script
            };
            return Some(LoaderReport::new(kind, Some(version), source));
        }
    }
    let mut names = top_level.clone();
    names.sort();
    for name in &names {
        if let Some((kind, version)) = parse_installer_name(name) {
            return Some(LoaderReport::new(kind, version, LoaderSource::Installer));
        }
    }
    let paths: Vec<String> = prepared
        .files
        .iter()
        .map(|file| file.rel_path.to_string_lossy().replace('\\', "/"))
        .collect();
    for path in &paths {
        if let Some((kind, version)) = parse_library_reference(path) {
            return Some(LoaderReport::new(
                kind,
                Some(version),
                LoaderSource::Libraries,
            ));
        }
    }
    None
}

/// The text of a small regular file, or `None`.
fn read_small(path: &Path) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_SCRIPT_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// `NeoForge` / `forge` / `FABRIC` as a loader kind.
fn loader_kind(name: &str) -> Option<LoaderKind> {
    match name.trim().to_ascii_lowercase().as_str() {
        "neoforge" | "neoforged" => Some(LoaderKind::NeoForge),
        "forge" | "minecraftforge" => Some(LoaderKind::Forge),
        "fabric" | "fabric_loader" | "fabricmc" => Some(LoaderKind::Fabric),
        "quilt" | "quilt_loader" => Some(LoaderKind::Quilt),
        _ => None,
    }
}

/// Drops a leading Minecraft version (`1.20.1-47.2.0` gives `47.2.0`).
fn strip_minecraft_prefix(version: &str) -> String {
    static PREFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^1\.\d+(?:\.\d+)?-").expect("static regex"));
    PREFIX.replace(version.trim(), "").into_owned()
}

/// A loader library folder named in `text`, such as
/// `libraries/net/neoforged/neoforge/21.1.77/unix_args.txt`.
fn parse_library_reference(text: &str) -> Option<(LoaderKind, String)> {
    static LIBRARY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"libraries[/\\]+(net[/\\]+neoforged[/\\]+neoforge|net[/\\]+neoforged[/\\]+forge|net[/\\]+minecraftforge[/\\]+forge|net[/\\]+fabricmc[/\\]+fabric-loader|org[/\\]+quiltmc[/\\]+quilt-loader)[/\\]+([0-9][0-9A-Za-z.+\-]*)",
        )
        .expect("static regex")
    });
    let captures = LIBRARY.captures(text)?;
    let group = captures[1].replace('\\', "/");
    let version = &captures[2];
    let kind = if group.contains("neoforged") {
        LoaderKind::NeoForge
    } else if group.contains("minecraftforge") {
        LoaderKind::Forge
    } else if group.contains("fabricmc") {
        LoaderKind::Fabric
    } else {
        LoaderKind::Quilt
    };
    let version = match kind {
        LoaderKind::Forge => strip_minecraft_prefix(version),
        LoaderKind::NeoForge if group.ends_with("/forge") => strip_minecraft_prefix(version),
        _ => version.to_string(),
    };
    Some((kind, version))
}

/// `NEOFORGE_VERSION=21.1.77` style assignments in a start script.
fn parse_script_variables(text: &str) -> Option<(LoaderKind, String)> {
    static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?mi)^\s*(?:set\s+|export\s+)?"?(NEOFORGE|FORGE|FABRIC_LOADER|FABRIC|QUILT_LOADER|QUILT)_VERSION"?\s*=\s*["']?([0-9][0-9A-Za-z.+\-]*)"#,
        )
        .expect("static regex")
    });
    let captures = ASSIGNMENT.captures(text)?;
    let kind = loader_kind(&captures[1])?;
    Some((kind, strip_minecraft_prefix(&captures[2])))
}

/// ServerStarterScripts' `variables.txt`: `MODLOADER=NeoForge` and
/// `MODLOADER_VERSION=21.1.77`.
fn parse_variables(text: &str) -> Option<(LoaderKind, String)> {
    let value = |key: &str| {
        text.lines().find_map(|line| {
            let (k, v) = line.split_once('=')?;
            (k.trim().eq_ignore_ascii_case(key))
                .then(|| v.trim().trim_matches(['"', '\'']).to_string())
        })
    };
    let kind = loader_kind(&value("MODLOADER")?)?;
    let version = value("MODLOADER_VERSION").filter(|v| !v.is_empty())?;
    Some((kind, strip_minecraft_prefix(&version)))
}

/// ServerStarter's `server-setup-config.yaml`: `modLoader:` and
/// `loaderVersion:`.
fn parse_server_starter(text: &str) -> Option<(LoaderKind, String)> {
    static KEY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?m)^\s*(modLoader|loaderVersion)\s*:\s*["']?([^"'\s#]+)"#)
            .expect("static regex")
    });
    let mut kind = None;
    let mut version = None;
    for captures in KEY.captures_iter(text) {
        match &captures[1] {
            "modLoader" => kind = loader_kind(&captures[2]),
            _ => version = Some(strip_minecraft_prefix(&captures[2])),
        }
    }
    Some((kind?, version?))
}

/// A loader installer or launcher jar shipped at the top of a server pack.
fn parse_installer_name(name: &str) -> Option<(LoaderKind, Option<String>)> {
    static INSTALLER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(neoforge|forge)-([0-9][0-9A-Za-z.+\-]*?)-(?:installer|shim|universal)\.jar$")
            .expect("static regex")
    });
    static FABRIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^fabric-server-mc\.[0-9.]+-loader\.([0-9][0-9.]*)-launcher\.[0-9.]+\.jar$")
            .expect("static regex")
    });
    let lower = name.to_ascii_lowercase();
    if let Some(captures) = INSTALLER.captures(&lower) {
        let kind = loader_kind(&captures[1])?;
        return Some((kind, Some(strip_minecraft_prefix(&captures[2]))));
    }
    if let Some(captures) = FABRIC.captures(&lower) {
        return Some((LoaderKind::Fabric, Some(captures[1].to_string())));
    }
    if lower == "fabric-server-launch.jar" {
        return Some((LoaderKind::Fabric, None));
    }
    if lower == "quilt-server-launch.jar" {
        return Some((LoaderKind::Quilt, None));
    }
    None
}

/// AMP's Minecraft module config: `Minecraft.ServerType` and the version
/// setting for that loader.
fn parse_amp_kvp(text: &str) -> Option<LoaderReport> {
    let value = |key: &str| {
        text.lines().find_map(|line| {
            let (k, v) = line.split_once('=')?;
            (k.trim() == key).then(|| v.trim().to_string())
        })
    };
    let kind = loader_kind(&value("Minecraft.ServerType")?)?;
    let setting = match kind {
        LoaderKind::NeoForge => "Minecraft.SpecificNeoForgeVersion",
        LoaderKind::Forge => "Minecraft.SpecificForgeVersion",
        LoaderKind::Fabric => "Minecraft.FabricLoaderVersion",
        LoaderKind::Quilt => "Minecraft.QuiltLoaderVersion",
    };
    let version = value(setting)
        .and_then(|v| v.split_whitespace().next().map(str::to_string))
        .filter(|v| v.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .map(|v| strip_minecraft_prefix(&v));
    Some(LoaderReport::new(kind, version, LoaderSource::AmpConfig))
}

/// How a library folder names its version subdirectories.
#[derive(Clone, Copy)]
enum VersionDirs {
    /// `<loader version>`.
    Plain,
    /// `<minecraft>-<loader version>`.
    MinecraftPrefixed,
}

/// Library folders whose subdirectories are loader versions, in detection
/// order. NeoForge for Minecraft 1.20.1 still used Forge's layout under the
/// `net.neoforged` group (`libraries/net/neoforged/forge/1.20.1-47.1.106/`).
const LIBRARY_DIRS: &[(LoaderKind, &[&str], VersionDirs)] = &[
    (
        LoaderKind::NeoForge,
        &["libraries", "net", "neoforged", "neoforge"],
        VersionDirs::Plain,
    ),
    (
        LoaderKind::NeoForge,
        &["libraries", "net", "neoforged", "forge"],
        VersionDirs::MinecraftPrefixed,
    ),
    (
        LoaderKind::Forge,
        &["libraries", "net", "minecraftforge", "forge"],
        VersionDirs::MinecraftPrefixed,
    ),
    (
        LoaderKind::Quilt,
        &["libraries", "org", "quiltmc", "quilt-loader"],
        VersionDirs::Plain,
    ),
    (
        LoaderKind::Fabric,
        &["libraries", "net", "fabricmc", "fabric-loader"],
        VersionDirs::Plain,
    ),
];

/// Finds the loader installed in `server_root`.
///
/// NeoForge, Forge, Quilt and Fabric are recognised by their library folders
/// (`libraries/net/neoforged/neoforge/<v>/`, for Minecraft 1.20.1
/// `libraries/net/neoforged/forge/<mc>-<v>/`, `libraries/net/minecraftforge/
/// forge/<mc>-<v>/`, `libraries/org/quiltmc/quilt-loader/<v>/`,
/// `libraries/net/fabricmc/fabric-loader/<v>/`); when several versions are
/// present, the most recently modified wins. Without libraries, a
/// `quilt-server-launch.jar`, or a `.fabric/` folder or
/// `fabric-server-launch.jar`, identifies the loader without a version.
pub fn detect_installed_loader(server_root: &Path) -> Option<DetectedLoader> {
    for (kind, parts, dirs) in LIBRARY_DIRS {
        let dir: PathBuf = parts
            .iter()
            .fold(server_root.to_path_buf(), |p, s| p.join(s));
        if let Some(name) = newest_subdir(&dir) {
            let version = match dirs {
                VersionDirs::MinecraftPrefixed => name
                    .split_once('-')
                    .map(|(_, loader)| loader.to_string())
                    .unwrap_or(name),
                VersionDirs::Plain => name,
            };
            return Some(DetectedLoader {
                kind: *kind,
                version: Some(version),
            });
        }
    }
    if server_root.join("quilt-server-launch.jar").is_file() {
        return Some(DetectedLoader {
            kind: LoaderKind::Quilt,
            version: None,
        });
    }
    if server_root.join(".fabric").is_dir()
        || server_root.join("fabric-server-launch.jar").is_file()
    {
        return Some(DetectedLoader {
            kind: LoaderKind::Fabric,
            version: None,
        });
    }
    None
}

/// The name of the most recently modified subdirectory of `dir`.
fn newest_subdir(dir: &Path) -> Option<String> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some((modified, name))
        })
        .max()
        .map(|(_, name)| name)
}

/// The plan notice comparing the loader a pack needs with the one found.
///
/// A different loader, or the same loader at a different known version, is
/// a mismatch; no loader at all is "not detected". The same loader whose
/// version cannot be read is no mismatch, since packctl cannot tell: it
/// yields a "Loader version unknown" notice shown only with `--verbose`.
pub fn loader_notice(
    req: &PackRequirements,
    detected: Option<&DetectedLoader>,
) -> Option<PlanNotice> {
    let wanted = req.loader.as_ref()?;
    let Some(found) = detected else {
        return Some(PlanNotice::general(format!(
            "Loader not detected\n  Pack requires {} {}; packctl could not find it in the server root.\n  packctl does not install mod loaders.",
            wanted.kind, wanted.version
        )));
    };
    if found.kind == wanted.kind {
        match found.version.as_deref() {
            Some(version) if version == wanted.version => return None,
            Some(_) => {}
            None => {
                return Some(PlanNotice {
                    verbose_only: true,
                    ..PlanNotice::general(format!(
                        "Loader version unknown\n  Pack requires {} {}; server has {}, but packctl could not read its version.",
                        wanted.kind, wanted.version, found.kind
                    ))
                });
            }
        }
    }
    Some(PlanNotice::general(format!(
        "Loader mismatch\n  Pack requires {} {}; server has {}.\n  packctl does not install mod loaders. Update the loader (for example in your panel) before starting the server.",
        wanted.kind,
        wanted.version,
        found.describe()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::LoaderRequirement;

    fn mkdir(root: &Path, rel: &str) {
        std::fs::create_dir_all(root.join(rel)).unwrap();
    }

    fn requires(kind: LoaderKind, version: &str) -> PackRequirements {
        PackRequirements {
            minecraft: Some("1.21.1".to_string()),
            loader: Some(LoaderRequirement {
                kind,
                version: version.to_string(),
            }),
        }
    }

    #[test]
    fn detects_neoforge_forge_fabric_quilt_from_fixture_trees() {
        let neoforge = tempfile::tempdir().unwrap();
        mkdir(neoforge.path(), "libraries/net/neoforged/neoforge/21.1.77");
        assert_eq!(
            detect_installed_loader(neoforge.path()),
            Some(DetectedLoader {
                kind: LoaderKind::NeoForge,
                version: Some("21.1.77".to_string())
            })
        );

        let forge = tempfile::tempdir().unwrap();
        mkdir(
            forge.path(),
            "libraries/net/minecraftforge/forge/1.20.1-47.3.0",
        );
        assert_eq!(
            detect_installed_loader(forge.path()),
            Some(DetectedLoader {
                kind: LoaderKind::Forge,
                version: Some("47.3.0".to_string())
            })
        );

        let fabric = tempfile::tempdir().unwrap();
        mkdir(
            fabric.path(),
            "libraries/net/fabricmc/fabric-loader/0.16.10",
        );
        assert_eq!(
            detect_installed_loader(fabric.path()),
            Some(DetectedLoader {
                kind: LoaderKind::Fabric,
                version: Some("0.16.10".to_string())
            })
        );

        let fabric_launcher = tempfile::tempdir().unwrap();
        std::fs::write(fabric_launcher.path().join("fabric-server-launch.jar"), b"").unwrap();
        assert_eq!(
            detect_installed_loader(fabric_launcher.path()),
            Some(DetectedLoader {
                kind: LoaderKind::Fabric,
                version: None
            })
        );

        let fabric_dir = tempfile::tempdir().unwrap();
        mkdir(fabric_dir.path(), ".fabric/remappedJars");
        assert_eq!(
            detect_installed_loader(fabric_dir.path()).map(|d| d.kind),
            Some(LoaderKind::Fabric)
        );

        let quilt = tempfile::tempdir().unwrap();
        mkdir(quilt.path(), "libraries/org/quiltmc/quilt-loader/0.27.1");
        assert_eq!(
            detect_installed_loader(quilt.path()),
            Some(DetectedLoader {
                kind: LoaderKind::Quilt,
                version: Some("0.27.1".to_string())
            })
        );

        let quilt_launcher = tempfile::tempdir().unwrap();
        std::fs::write(quilt_launcher.path().join("quilt-server-launch.jar"), b"").unwrap();
        assert_eq!(
            detect_installed_loader(quilt_launcher.path()),
            Some(DetectedLoader {
                kind: LoaderKind::Quilt,
                version: None
            })
        );

        let vanilla = tempfile::tempdir().unwrap();
        mkdir(vanilla.path(), "libraries/com/mojang");
        assert_eq!(detect_installed_loader(vanilla.path()), None);
    }

    #[test]
    fn newest_version_directory_wins() {
        let root = tempfile::tempdir().unwrap();
        mkdir(root.path(), "libraries/net/neoforged/neoforge/21.1.50");
        std::thread::sleep(std::time::Duration::from_millis(50));
        mkdir(root.path(), "libraries/net/neoforged/neoforge/21.1.77");
        assert_eq!(
            detect_installed_loader(root.path())
                .unwrap()
                .version
                .as_deref(),
            Some("21.1.77")
        );
    }

    #[test]
    fn notice_on_mismatch_and_missing() {
        let req = requires(LoaderKind::NeoForge, "21.1.77");
        let older = DetectedLoader {
            kind: LoaderKind::NeoForge,
            version: Some("21.1.50".to_string()),
        };
        let notice = loader_notice(&req, Some(&older)).unwrap();
        assert_eq!(
            notice.message,
            "Loader mismatch\n  Pack requires NeoForge 21.1.77; server has NeoForge 21.1.50.\n  packctl does not install mod loaders. Update the loader (for example in your panel) before starting the server."
        );
        assert!(!notice.verbose_only);

        let fabric = DetectedLoader {
            kind: LoaderKind::Fabric,
            version: None,
        };
        assert!(
            loader_notice(&req, Some(&fabric))
                .unwrap()
                .message
                .contains("server has Fabric (unknown version).")
        );

        let missing = loader_notice(&req, None).unwrap();
        assert_eq!(
            missing.message,
            "Loader not detected\n  Pack requires NeoForge 21.1.77; packctl could not find it in the server root.\n  packctl does not install mod loaders."
        );
        assert!(!missing.verbose_only);
    }

    #[test]
    fn same_loader_with_unknown_version_is_a_verbose_note() {
        let req = requires(LoaderKind::Fabric, "0.16.10");
        let unknown = DetectedLoader {
            kind: LoaderKind::Fabric,
            version: None,
        };
        let notice = loader_notice(&req, Some(&unknown)).unwrap();
        assert!(notice.verbose_only);
        assert_eq!(
            notice.message,
            "Loader version unknown\n  Pack requires Fabric 0.16.10; server has Fabric, but packctl could not read its version."
        );
    }

    #[test]
    fn detects_neoforge_for_minecraft_1_20_1() {
        let root = tempfile::tempdir().unwrap();
        mkdir(root.path(), "libraries/net/neoforged/forge/1.20.1-47.1.106");
        assert_eq!(
            detect_installed_loader(root.path()),
            Some(DetectedLoader {
                kind: LoaderKind::NeoForge,
                version: Some("47.1.106".to_string())
            })
        );
        let req = requires(LoaderKind::NeoForge, "47.1.106");
        let detected = detect_installed_loader(root.path());
        assert_eq!(loader_notice(&req, detected.as_ref()), None);
    }

    #[test]
    fn none_when_matching() {
        let req = requires(LoaderKind::Fabric, "0.16.10");
        let exact = DetectedLoader {
            kind: LoaderKind::Fabric,
            version: Some("0.16.10".to_string()),
        };
        assert_eq!(loader_notice(&req, Some(&exact)), None);
        // No loader requirement: nothing to compare.
        let no_loader = PackRequirements {
            minecraft: Some("1.21.1".to_string()),
            loader: None,
        };
        assert_eq!(loader_notice(&no_loader, None), None);
    }

    fn pack_with(files: &[(&str, &str)]) -> (tempfile::TempDir, PreparedPack) {
        let tmp = tempfile::tempdir().unwrap();
        let mut prepared = Vec::new();
        for (rel, text) in files {
            let path = tmp.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            prepared.push(crate::providers::PreparedFile {
                rel_path: PathBuf::from(rel),
                size: text.len() as u64,
                sha256: String::new(),
            });
        }
        let pack = PreparedPack {
            name: "p".to_string(),
            version: Default::default(),
            root: tmp.path().to_path_buf(),
            files: prepared,
            requirements: None,
            notices: Vec::new(),
            artifact: None,
        };
        (tmp, pack)
    }

    #[test]
    fn live_loader_prefers_amp_config_then_run_script_then_libraries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Minecraft");
        mkdir(&root, "libraries/net/neoforged/neoforge/21.1.300");
        let found = detect_live_loader(&root).unwrap();
        assert_eq!(found.source, LoaderSource::Libraries);
        assert_eq!(found.version.as_deref(), Some("21.1.300"));

        std::fs::write(
            root.join("run.sh"),
            "#!/bin/sh\njava @user_jvm_args.txt @libraries/net/neoforged/neoforge/21.1.265/unix_args.txt \"$@\"\n",
        )
        .unwrap();
        let found = detect_live_loader(&root).unwrap();
        assert_eq!(
            (found.kind, found.version.as_deref(), found.source),
            (LoaderKind::NeoForge, Some("21.1.265"), LoaderSource::Script)
        );

        std::fs::write(
            tmp.path().join("MinecraftModule.kvp"),
            "Minecraft.ServerType=NeoForge\nMinecraft.SpecificForgeVersion=65.0.3 (mc 26.2)\nMinecraft.SpecificNeoForgeVersion=21.1.266\n",
        )
        .unwrap();
        let found = detect_live_loader(&root).unwrap();
        assert_eq!(
            (found.kind, found.version.as_deref(), found.source),
            (
                LoaderKind::NeoForge,
                Some("21.1.266"),
                LoaderSource::AmpConfig
            )
        );

        std::fs::write(
            tmp.path().join("MinecraftModule.kvp"),
            "Minecraft.ServerType=Forge\nMinecraft.SpecificForgeVersion=1.20.1-47.3.0\n",
        )
        .unwrap();
        let found = detect_live_loader(&root).unwrap();
        assert_eq!(
            (found.kind, found.version.as_deref()),
            (LoaderKind::Forge, Some("47.3.0"))
        );

        std::fs::write(
            tmp.path().join("MinecraftModule.kvp"),
            "Minecraft.ServerType=Vanilla\n",
        )
        .unwrap();
        assert_eq!(
            detect_live_loader(&root).unwrap().source,
            LoaderSource::Script
        );
    }

    #[test]
    fn windows_run_script_and_forge_libraries_are_read() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("run.bat"),
            "java @user_jvm_args.txt @libraries\\net\\minecraftforge\\forge\\1.20.1-47.2.0\\win_args.txt %*\r\n",
        )
        .unwrap();
        let found = detect_live_loader(root.path()).unwrap();
        assert_eq!(
            (found.kind, found.version.as_deref()),
            (LoaderKind::Forge, Some("47.2.0"))
        );
    }

    #[test]
    fn pack_loader_from_scripts_configs_installers_and_libraries() {
        type Case<'a> = (
            &'a [(&'a str, &'a str)],
            LoaderKind,
            Option<&'a str>,
            LoaderSource,
        );
        let cases: &[Case<'_>] = &[
            (
                &[(
                    "startserver.sh",
                    "#!/bin/sh\nNEOFORGE_VERSION=21.1.234\nINSTALLER=x\n",
                )],
                LoaderKind::NeoForge,
                Some("21.1.234"),
                LoaderSource::Script,
            ),
            (
                &[("startserver.bat", "set FORGE_VERSION=1.20.1-47.2.0\r\n")],
                LoaderKind::Forge,
                Some("47.2.0"),
                LoaderSource::Script,
            ),
            (
                &[(
                    "variables.txt",
                    "MINECRAFT_VERSION=1.21.1\nMODLOADER=NeoForge\nMODLOADER_VERSION=21.1.77\n",
                )],
                LoaderKind::NeoForge,
                Some("21.1.77"),
                LoaderSource::PackConfig,
            ),
            (
                &[(
                    "server-setup-config.yaml",
                    "install:\n  modLoader: fabric\n  loaderVersion: \"0.16.10\"\n",
                )],
                LoaderKind::Fabric,
                Some("0.16.10"),
                LoaderSource::PackConfig,
            ),
            (
                &[("neoforge-21.1.265-installer.jar", "")],
                LoaderKind::NeoForge,
                Some("21.1.265"),
                LoaderSource::Installer,
            ),
            (
                &[("forge-1.20.1-47.3.0-installer.jar", "")],
                LoaderKind::Forge,
                Some("47.3.0"),
                LoaderSource::Installer,
            ),
            (
                &[(
                    "fabric-server-mc.1.21.1-loader.0.16.10-launcher.1.0.1.jar",
                    "",
                )],
                LoaderKind::Fabric,
                Some("0.16.10"),
                LoaderSource::Installer,
            ),
            (
                &[(
                    "libraries/net/fabricmc/fabric-loader/0.16.9/fabric-loader-0.16.9.jar",
                    "",
                )],
                LoaderKind::Fabric,
                Some("0.16.9"),
                LoaderSource::Libraries,
            ),
        ];
        for (files, kind, version, source) in cases {
            let (_tmp, pack) = pack_with(files);
            let found = detect_pack_loader(&pack).unwrap_or_else(|| panic!("{files:?}"));
            assert_eq!(
                (found.kind, found.version.as_deref(), found.source),
                (*kind, *version, *source),
                "{files:?}"
            );
        }
        let (_tmp, pack) = pack_with(&[("config/a.toml", "NEOFORGE_VERSION=1")]);
        assert_eq!(
            detect_pack_loader(&pack),
            None,
            "only top-level scripts count"
        );
    }

    #[test]
    fn pack_manifest_requirements_win() {
        let (_tmp, mut pack) = pack_with(&[("startserver.sh", "NEOFORGE_VERSION=21.1.1\n")]);
        pack.requirements = Some(requires(LoaderKind::Fabric, "0.16.10"));
        let found = detect_pack_loader(&pack).unwrap();
        assert_eq!(
            (found.kind, found.version.as_deref(), found.source),
            (
                LoaderKind::Fabric,
                Some("0.16.10"),
                LoaderSource::PackManifest
            )
        );
    }

    #[test]
    fn upgrade_and_change_rules() {
        let report = |kind, version: Option<&str>| LoaderReport {
            kind,
            version: version.map(str::to_string),
            source: LoaderSource::Script,
        };
        let live = report(LoaderKind::NeoForge, Some("21.1.265"));
        let newer = report(LoaderKind::NeoForge, Some("21.1.300"));
        let older = report(LoaderKind::NeoForge, Some("21.1.234"));
        let same = report(LoaderKind::NeoForge, Some("21.1.265"));
        let unknown = report(LoaderKind::NeoForge, None);
        let fabric = report(LoaderKind::Fabric, Some("0.16.10"));
        assert!(newer.needs_upgrade_from(&live) && newer.differs_from(&live));
        assert!(!older.needs_upgrade_from(&live) && older.differs_from(&live));
        assert!(!same.needs_upgrade_from(&live) && !same.differs_from(&live));
        assert!(!unknown.needs_upgrade_from(&live) && !unknown.differs_from(&live));
        assert!(fabric.needs_upgrade_from(&live) && fabric.differs_from(&live));
        assert_eq!(
            compare_versions("21.1.9", "21.1.10"),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_versions("47.2.0", "47.2"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            compare_versions("1.0.0-beta", "1.0.0-beta"),
            std::cmp::Ordering::Equal
        );
    }
}
