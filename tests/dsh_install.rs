use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::tempdir;

fn install(root: &Path, target: &str, flags: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_engram"));
    cmd.env("DSH_HOME", root.join("custom"))
        .arg("--config")
        .arg(root.join("config.json"))
        .arg("--kb")
        .arg(root.join("知识库 #1"))
        .args(["install", target, "--no-build", "--json"]);
    if target != "deepseek-harness" {
        cmd.arg("--home").arg(root);
    }
    cmd.args(flags).output().unwrap()
}

fn success(out: Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn buddy_install_preserves_each_original_and_skips_unchanged_configuration() {
    for client in ["workbuddy", "codebuddy"] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join(format!(".{client}"));
        fs::create_dir(&dir).unwrap();
        let config = dir.join("mcp.json");
        let original = r#"{ "other": 1, "mcpServers": {} }"#;
        fs::write(&config, original).unwrap();
        success(install(root, client, &[]));
        let first = fs::read_to_string(&config).unwrap();
        assert_ne!(first, original);
        success(install(root, client, &[]));
        assert_eq!(
            fs::read_to_string(dir.join("mcp.json.bak")).unwrap(),
            original
        );
        assert!(!dir.join("mcp.json.bak.1").exists());
        let changed = first
            .replace(r#""other": 1"#, r#""other": 2"#)
            .replace("知识库 #1", "other-kb");
        fs::write(&config, &changed).unwrap();
        success(install(root, client, &[]));
        assert_eq!(
            fs::read_to_string(dir.join("mcp.json.bak")).unwrap(),
            original
        );
        assert_eq!(
            fs::read_to_string(dir.join("mcp.json.bak.1")).unwrap(),
            changed
        );
        assert!(fs::read_to_string(&config)
            .unwrap()
            .contains(r#""other": 2"#));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in ["mcp.json", "mcp.json.bak", "mcp.json.bak.1"] {
                assert_eq!(
                    dir.join(file).metadata().unwrap().permissions().mode() & 0o077,
                    0
                );
            }
        }
    }
}

#[test]
fn blocked_backup_stops_install_before_overwriting_client_configuration() {
    for (client, name, original) in [
        ("workbuddy", "mcp.json", "{}"),
        ("codebuddy", "mcp.json", "{}"),
        ("dsh", "cordis.patch.yml", "[]\n"),
    ] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join(format!(".{client}"));
        fs::create_dir_all(dir.join(format!("{name}.bak"))).unwrap();
        fs::write(dir.join(name), original).unwrap();
        let result = install(root, client, &[]);
        assert!(!result.status.success(), "{client}");
        assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), original);
        assert!(!dir.join("skills").exists());
        assert!(!root.join("config.json").exists());
    }
}

#[test]
fn install_all_checks_both_backups_before_changing_either_client() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let original = r#"{"mcpServers":{"existing":{"command":"example"}}}"#;
    let clients = [root.join(".workbuddy"), root.join(".codebuddy")];
    for dir in &clients {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("mcp.json"), original).unwrap();
    }
    fs::create_dir(clients[1].join("mcp.json.bak")).unwrap();
    success(install(root, "all", &["--dry-run"]));
    assert!(!clients[0].join("mcp.json.bak").exists());
    assert!(!install(root, "all", &[]).status.success());
    for dir in &clients {
        assert_eq!(fs::read_to_string(dir.join("mcp.json")).unwrap(), original);
        assert!(!dir.join("skills").exists());
    }
    assert!(!root.join("config.json").exists());
}

#[test]
fn installs_shared_server_without_rewriting_profile_or_existing_yaml() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let dsh = root.join(".dsh");
    let desktop = dsh.join("profiles/desktop");
    fs::create_dir_all(&desktop).unwrap();
    let patch = dsh.join("cordis.patch.yml");
    let profile = desktop.join("cordis.patch.yml");
    fs::write(&profile, "# default template\n[]\n").unwrap();
    let other = "# retain comment\n- id: mcp-manager\n  config:\n    servers:\n      docs: {transport: stdio, command: docs}\n";
    fs::write(&patch, other).unwrap();
    let plan = success(install(root, "dsh", &["--dry-run"]));
    assert_eq!(plan["actions"][1]["path"], patch.to_str().unwrap());
    assert_eq!(plan["actions"][1]["applied"], false);
    assert!(!root.join("config.json").exists());
    assert!(!dsh.join("skills").exists());
    assert!(!patch.with_extension("yml.bak").exists());
    assert_eq!(fs::read_to_string(&patch).unwrap(), other);
    let result = success(install(root, "dsh", &[]));
    assert!(!root.join("custom").exists());
    assert_eq!(
        fs::read_to_string(profile).unwrap(),
        "# default template\n[]\n"
    );
    assert_eq!(
        fs::read_to_string(patch.with_extension("yml.bak")).unwrap(),
        other
    );
    let text = fs::read_to_string(&patch).unwrap();
    assert!(text.starts_with(other));
    let rows: Vec<Value> = serde_saphyr::from_str(&text).unwrap();
    assert_eq!(rows.len(), 2);
    let server = &rows[1]["insert"][0];
    assert_eq!(server["name"], "@deepseek-ai/dsh-mcp-manager/server");
    let cfg = &server["config"];
    assert_eq!(cfg, &result["mcp_entry"]);
    assert_eq!(cfg["serverName"], "engram");
    assert_eq!(cfg["transport"], "stdio");
    assert_eq!(cfg["command"], env!("CARGO_BIN_EXE_engram"));
    assert_eq!(
        cfg["args"],
        serde_json::json!([
            "--config",
            root.join("config.json"),
            "--kb",
            root.join("知识库 #1"),
            "mcp"
        ])
    );
    assert_eq!(cfg["env"]["DSH_HOME"], dsh.to_str().unwrap());
    for name in [
        "SKILL.md",
        "references/clients.md",
        "references/commands.md",
    ] {
        assert!(dsh.join("skills/engram").join(name).is_file());
    }
    success(install(root, "dsh", &[]));
    assert_eq!(fs::read_to_string(&patch).unwrap(), text);
    assert!(!patch.with_extension("yml.bak.1").exists());
}

#[test]
fn respects_custom_home_selective_install_and_legacy_all() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let dsh = root.join("custom");
    let patch = dsh.join("cordis.patch.yml");
    success(install(root, "all", &[]));
    assert!(!root.join(".dsh").exists() && !dsh.exists());
    success(install(root, "deepseek-harness", &["--no-skill"]));
    assert!(patch.is_file() && !dsh.join("skills").exists());
    fs::write(&patch, "# user patch\n[]\n").unwrap();
    success(install(root, "deepseek-harness", &["--no-mcp"]));
    assert!(dsh.join("skills/engram/SKILL.md").is_file());
    assert_eq!(fs::read_to_string(&patch).unwrap(), "# user patch\n[]\n");
    success(install(root, "deepseek-harness", &[]));
    let text = fs::read_to_string(&patch).unwrap();
    assert!(text.starts_with("# user patch\n"));
    let rows: Vec<Value> = serde_saphyr::from_str(&text).unwrap();
    assert_eq!(rows.len(), 1);
}

#[test]
fn rejects_invalid_or_conflicting_mcp_before_writing_anything() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let dsh = root.join(".dsh");
    let patch = dsh.join("cordis.patch.yml");
    fs::create_dir_all(&dsh).unwrap();
    for bad in [
        "- invalid: [\n  WILL_NOT_PRINT",
        "mcpServers: {}",
        "- id: mcp-manager\n  config:\n    servers:\n      engram: {transport: stdio, command: custom}\n",
        "- insert:\n    - id: mcp-server-engram\n      name: custom\n",
    ] {
        fs::write(&patch, bad).unwrap();
        let failure = install(root, "dsh", &[]);
        assert!(!failure.status.success());
        assert!(!String::from_utf8_lossy(&failure.stderr).contains("WILL_NOT_PRINT"));
        assert_eq!(fs::read_to_string(&patch).unwrap(), bad);
        assert!(!patch.with_extension("yml.bak").exists());
        assert!(!dsh.join("skills").exists());
        assert!(!root.join("config.json").exists());
    }
}

#[test]
fn updating_paths_keeps_prior_backups_and_user_expressions() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let dsh = root.join(".dsh");
    fs::create_dir_all(&dsh).unwrap();
    let patch = dsh.join("cordis.patch.yml");
    let other = "- id: custom\n  config:\n    path: !!js process.env.CUSTOM\n";
    fs::write(&patch, other).unwrap();
    success(install(root, "dsh", &[]));
    let prior = fs::read_to_string(&patch).unwrap();
    let new_kb = root.join("KB 2");
    success(
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .arg("--config")
            .arg(root.join("config.json"))
            .arg("--kb")
            .arg(&new_kb)
            .args(["install", "dsh", "--home"])
            .arg(root)
            .args(["--no-build", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        fs::read_to_string(patch.with_extension("yml.bak")).unwrap(),
        other
    );
    assert_eq!(
        fs::read_to_string(patch.with_extension("yml.bak.1")).unwrap(),
        prior
    );
    let text = fs::read_to_string(&patch).unwrap();
    assert!(text.starts_with(other));
    let rows: Vec<Value> = serde_saphyr::from_str(&text).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[1]["insert"][0]["config"]["args"][3],
        new_kb.to_str().unwrap()
    );
}

#[test]
fn avoids_duplicate_registration_in_a_profile() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let dsh = root.join(".dsh");
    let web = dsh.join("profiles/web");
    fs::create_dir_all(&web).unwrap();
    fs::write(web.join("cordis.patch.yml"), "- id: mcp-manager\n  config:\n    servers:\n      engram: {transport: stdio, command: custom}\n").unwrap();
    let failure = install(root, "dsh", &["--dry-run"]);
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("--no-mcp"));
    assert!(!dsh.join("cordis.patch.yml").exists());
}
