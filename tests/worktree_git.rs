//! Exercise real Git registrations without using the caller's Git or Engram configuration.
#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};

fn isolated(root: &Path, program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", root)
        .current_dir(root);
    command
}

fn run(command: &mut Command) -> String {
    let out = command.output().unwrap();
    assert!(out.status.success(), "{command:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn real_git_paths_and_live_registrations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let projects = root.join("projects");
    let main = projects.join("Main");
    fs::create_dir_all(&main).unwrap();
    symlink(&projects, root.join("link")).unwrap();
    let git = |args: &[&str]| {
        run(isolated(&root, "git")
            .current_dir(&main)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args))
    };
    git(&["init", "--quiet", "--template="]);
    // Detached checkouts from an empty tree. No staging or branch updates.
    let tree = git(&["mktree"]);
    let oid = git(&["commit-tree", &tree, "-m", "fixture"]);
    let add = |dir: &str| git(&["worktree", "add", "--detach", dir, &oid]);
    add("../task A");
    add(".trees/nested");

    let logs = root.join("logs");
    fs::create_dir(&logs).unwrap();
    for (id, path) in [
        ("base", "projects/Main"),
        ("peer", "projects/task A"),
        ("nested", "projects/Main/.trees/nested"),
        ("linked", "link/Main"),
        ("linkchild", "link/Main/.trees/nested/src"),
        ("lower", "projects/main"),
        ("lowerchild", "projects/main/.trees/nested/src"),
    ] {
        let meta = json!({"type":"session_meta","payload":{"id":id,"cwd":root.join(path)}});
        let msg =
            json!({"type":"event_msg","payload":{"type":"user_message","message":"JuniperProbe"}});
        fs::write(
            logs.join(format!("rollout-{id}.jsonl")),
            format!("{meta}\n{msg}\n"),
        )
        .unwrap();
    }
    let config = json!({
        "kb_root": root.join("kb"), "sources_only": true,
        "sources": [{"agent":"codex", "root":logs}],
        "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}
    });
    fs::write(root.join("config.json"), config.to_string()).unwrap();
    let cli = || {
        let mut command = isolated(&root, env!("CARGO_BIN_EXE_engram"));
        command.args(["--config", "config.json"]);
        command
    };
    run(cli().args(["build", "--json"]));
    let check = |path: &str, only: bool, expected: &[&str]| {
        let mut query = cli();
        query
            .args(["search", "JuniperProbe", "--json", "--limit", "12", "--cwd"])
            .arg(root.join(path));
        if only {
            query.arg("--worktree-only");
        }
        let response: Value = serde_json::from_str(&run(&mut query)).unwrap();
        let mut ids: Vec<_> = response["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| {
                hit["canonical_id"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("codex:")
                    .unwrap()
            })
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, expected, "{path}, worktree_only={only}");
    };
    for path in [
        "projects/Main",
        "projects/task A",
        "projects/Main/.trees/nested",
        "link/task A",
    ] {
        check(path, false, &["base", "nested", "peer"]);
    }
    check(
        "link/Main",
        false,
        &["base", "linkchild", "linked", "nested", "peer"],
    );
    check("link/Main", true, &["base", "linked"]);
    if projects.join("main").exists() {
        check(
            "projects/main",
            false,
            &["base", "lower", "lowerchild", "nested", "peer"],
        );
        check("projects/main", true, &["base", "lower"]);
    } else {
        check("projects/main", false, &["lower", "lowerchild"]);
    }

    // Keep both the index and the MCP server alive while the registry changes.
    let mut server = cli()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut input = server.stdin.take().unwrap();
        let mut output = BufReader::new(server.stdout.take().unwrap());
        let mut rpc = |id: u64, method: &str, params: Value| {
            let req = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
            writeln!(input, "{req}").unwrap();
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(reply["id"], id);
            assert!(reply["error"].is_null(), "{reply}");
            if method == "initialize" {
                let ready = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
                writeln!(input, "{ready}").unwrap();
            }
            reply
        };
        rpc(1, "initialize", json!({"protocolVersion":"2025-03-26"}));
        let mut check_peer = |id, present| {
            let reply = rpc(
                id,
                "tools/call",
                json!({"name":"engram_search",
                "arguments":{"cwd":main,"query":"JuniperProbe","limit":12}}),
            );
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            assert!(
                text.contains("codex:base") && text.contains("codex:nested"),
                "{text}"
            );
            assert_eq!(text.contains("codex:peer"), present, "{text}");
        };
        check_peer(2, true);
        git(&["worktree", "remove", "../task A"]);
        check_peer(3, false);
        add("../task A");
        check_peer(4, true);
    }
    assert!(server.wait().unwrap().success());
}
