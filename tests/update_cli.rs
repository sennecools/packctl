//! Unattended `packctl update --to` runs: lifecycle/JSON switches and `upstream_owned`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Server {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    root: PathBuf,
    marker: PathBuf,
}

const QUESTS: &str = "config/ftbquests/quests";

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = std::fs::File::create(path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    for (name, data) in entries {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap();
}

fn write(root: &Path, rel: &str, data: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

fn read(root: &Path, rel: &str) -> String {
    std::fs::read_to_string(root.join(rel)).unwrap()
}

/// A server on two local archives whose controller commands leave a marker if run.
fn server() -> Server {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = tmp.path().join("server");
    let marker = tmp.path().join("controller-ran");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(root.join("packs")).unwrap();
    let touch = format!("[\"touch\", {:?}]", marker.to_str().unwrap());
    let profile = format!(
        "upstream_owned = [\"{QUESTS}/**\"]\nname = \"quests\"\n\n[server]\nroot = \".\"\n\n\
         [pack]\nprovider = \"local\"\n\n[overlay]\npath = \"overlay\"\n\n\
         [controller]\ntype = \"command\"\n\n[controller.command]\n\
         status = {touch}\nstop = {touch}\nstart = {touch}\n"
    );
    write(&root, ".packctl.toml", profile.as_bytes());
    write(
        &root,
        ".packctlignore",
        format!("{QUESTS}/lang\n").as_bytes(),
    );
    for (version, chapter) in [("1.0", b"A1".as_slice()), ("2.0", b"A2".as_slice())] {
        write_zip(
            &root.join(format!("packs/pack-{version}.zip")),
            &[
                ("mods/quests.jar", b"Q"),
                ("config/ftbquests/quests/chapters/a.snbt", chapter),
                ("config/ftbquests/quests/reward_tables/0C5D.snbt", b"R"),
            ],
        );
    }
    Server {
        _tmp: tmp,
        home,
        root,
        marker,
    }
}

fn packctl(server: &Server, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_packctl"))
        .args(args)
        .env("PACKCTL_HOME", &server.home)
        .env("XDG_CONFIG_HOME", &server.home)
        .env("HOME", &server.home)
        .env_remove("CF_API_KEY")
        .current_dir(&server.root)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn json(output: &Output) -> serde_json::Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("{err}: {}", String::from_utf8_lossy(&output.stdout)))
}

#[test]
fn update_to_with_no_lifecycle_and_json_never_runs_the_controller() {
    let server = server();
    let result = json(&packctl(
        &server,
        &["update", "--to", "pack-1.0", "--no-lifecycle", "--json"],
    ));
    assert_eq!(result["target_version"], "pack-1.0");
    assert_eq!(result["committed"], true);
    assert_eq!(result["plan_digest"].as_str().map(str::len), Some(64));
    assert!(result["snapshot"].is_string());
    assert_eq!(
        read(&server.root, "config/ftbquests/quests/chapters/a.snbt"),
        "A1"
    );
    assert!(!server.marker.exists(), "the controller was contacted");

    let again = json(&packctl(
        &server,
        &["update", "--to", "pack-1.0", "--no-lifecycle", "--json"],
    ));
    assert_eq!(again["committed"], false, "already up to date");
}

#[test]
fn upstream_owned_runtime_rewrites_converge_and_outside_files_still_block() {
    let server = server();
    let installed = packctl(
        &server,
        &["update", "--to", "pack-1.0", "--no-lifecycle", "--json"],
    );
    json(&installed);

    // The quest mod renames, rewrites and adds files under its tree.
    let quests = server.root.join(QUESTS);
    std::fs::rename(
        quests.join("reward_tables/0C5D.snbt"),
        quests.join("reward_tables/seed_bag.snbt"),
    )
    .unwrap();
    write(&quests, "chapters/a.snbt", b"A1 rewritten");
    write(&quests, "chapters/extra.snbt", b"mod-made");
    write(&quests, "lang/en_us.snbt", b"translated");

    let plan = json(&packctl(&server, &["plan", "--to", "pack-2.0", "--json"]));
    assert_eq!(plan["blocked_reasons"], serde_json::json!([]), "{plan:#}");

    let result = json(&packctl(
        &server,
        &["update", "--to", "pack-2.0", "--no-lifecycle", "--json"],
    ));
    assert_eq!(result["committed"], true);
    assert_eq!(read(&quests, "chapters/a.snbt"), "A2");
    assert_eq!(read(&quests, "reward_tables/0C5D.snbt"), "R");
    assert_eq!(
        read(&quests, "lang/en_us.snbt"),
        "translated",
        ".packctlignore wins"
    );
    assert!(!quests.join("reward_tables/seed_bag.snbt").exists());
    assert!(!quests.join("chapters/extra.snbt").exists());

    // A hand-made file outside the upstream-owned tree is still refused.
    write(&server.root, "config/admin.toml", b"mine");
    write(&quests, "chapters/a.snbt", b"rewritten again");
    let blocked = packctl(
        &server,
        &["update", "--to", "pack-2.0", "--no-lifecycle", "--json"],
    );
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert_eq!(blocked.status.code(), Some(5), "{stderr}");
    assert!(stderr.contains("force_sync_required"), "{stderr}");
    assert!(blocked.stdout.is_empty());
    assert_eq!(read(&server.root, "config/admin.toml"), "mine");
    assert_eq!(read(&quests, "chapters/a.snbt"), "rewritten again");
    assert!(!server.marker.exists(), "the controller was contacted");
}
