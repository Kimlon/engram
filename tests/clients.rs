use engram::{config::Config, mcp::handle_rpc_checked};
use serde_json::{json, Value};
use std::{fs, process::Command};
use tempfile::TempDir;

#[test]
fn compare_embedded_references_without_installing_or_assuming_a_live_server() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_engram"))
            .arg("clients")
            .arg("--home")
            .arg(home)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let missing = run(&[]);
    assert_eq!(missing["mcp"], "unknown");
    assert_eq!(missing["skills"]["codex"]["status"], "missing");
    assert!(!home.join(".codex").exists());
    let path = home.join(".codex/skills/engram");
    fs::create_dir_all(path.join("references")).unwrap();
    for file in [
        "SKILL.md",
        "references/clients.md",
        "references/commands.md",
    ] {
        fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file),
            path.join(file),
        )
        .unwrap();
    }
    let cfg = Config {
        sources_only: true,
        ..Config::default()
    };
    let status = handle_rpc_checked(
        &cfg,
        home,
        "tools/call",
        &json!({"name":"engram_status","arguments":{}}),
    )
    .unwrap();
    let report: Value =
        serde_json::from_str(status["content"][0]["text"].as_str().unwrap()).unwrap();
    let version = report["server_version"].as_str().unwrap();
    let bundle = report["skill_bundle"].as_str().unwrap();
    let good = run(&["--mcp-version", version, "--mcp-bundle", bundle]);
    assert_eq!(good["skills"]["codex"]["status"], "match");
    assert_eq!(good["mcp"], "match");
    assert_eq!(good["cli_version"], version);
    assert_eq!(good["skills"]["codex"]["version"], version);
    fs::write(path.join("references/clients.md"), "private text").unwrap();
    let drift = run(&["--mcp-version", "0.1.0"]);
    assert_eq!(drift["skills"]["codex"]["status"], "drift");
    assert_eq!(drift["mcp"], "drift");
    assert!(!drift.to_string().contains("private text"));
    assert_eq!(run(&["--mcp-version", version])["mcp"], "version_only");
    assert_eq!(
        run(&["--mcp-version", version, "--mcp-bundle", "different"])["mcp"],
        "drift"
    );
}
