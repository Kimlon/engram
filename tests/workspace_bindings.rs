//! A manual workspace belongs to one canonical session, independently of the archived source.
use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use engram::db::Database;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::TempDir;

const MISSING: &str = "codex:shared";
const KNOWN: &str = "codex:shared-next";
const ORIGINAL: &str = "/source/desktop";
const TARGET: &str = "/work/reader";
const TOPIC: &str = "ArchiveProbe";

fn codex(root: &Path, id: &str, cwd: &str) {
    let meta = json!({"type":"session_meta","timestamp":1765000000,"payload":{"id":id,"cwd":cwd}});
    let user = json!({"type":"event_msg","timestamp":1765000001,"payload":{"type":"user_message","message":TOPIC}});
    fs::write(
        root.join(format!("codex/rollout-{id}.jsonl")),
        format!("{meta}\n{user}\n"),
    )
    .unwrap();
}

struct Archive(TempDir);

impl Archive {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("codex")).unwrap();
        for (id, cwd) in [
            ("shared", ""),
            ("shared-next", ORIGINAL),
            ("peer", ORIGINAL),
        ] {
            codex(root, id, cwd);
        }
        let claude = json!({"type":"user","timestamp":1765000001,"sessionId":"shared",
            "message":{"role":"user","content":TOPIC}});
        fs::write(root.join("claude.jsonl"), format!("{claude}\n")).unwrap();
        let kb = root.join("kb");
        let config: Config = serde_json::from_value(json!({
            "kb_root":kb, "sources_only":true,
            "sources":[{"agent":"codex","root":root.join("codex")},
                       {"agent":"claude","root":root.join("claude.jsonl")}],
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0},
            "workspace_aliases":{"reader":[TARGET],"both":[TARGET,ORIGINAL]}
        }))
        .unwrap();
        config.save(Some(&root.join("config.json"))).unwrap();
        let build = run_build(&config, &kb, &BuildOptions::default()).unwrap();
        assert_eq!(build.sessions_total, 4, "{:?}", build.warnings);
        assert_eq!(build.gate.status, "active");
        Self(tmp)
    }

    fn command(&self, args: &[&str]) -> Command {
        let root = self.0.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_engram"));
        command
            .current_dir(root)
            .env("HOME", root.canonicalize().unwrap())
            .arg("--config")
            .arg(root.join("config.json"))
            .args(args);
        command
    }

    fn cli(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.cli(&[args, &["--json"]].concat())).unwrap()
    }

    fn reject(&self, args: &[&str]) {
        let out = self.command(args).output().unwrap();
        assert!(!out.status.success(), "unexpected success: {args:?}");
    }

    fn bind(&self, id: &str, cwd: &str) -> Value {
        self.json(&["workspace", "bind", id, "--cwd", cwd])
    }

    fn assert_source_cwd(&self, id: &str, expected: &str) {
        let db = Database::open_readonly(&self.0.path().join("kb")).unwrap();
        let (session, source): (String, String) = db.conn.query_row(
            "SELECT s.cwd, r.cwd FROM sessions s JOIN source_records r USING (canonical_id,source_path)
             WHERE s.canonical_id=?1", [id], |row| Ok((row.get(0)?, row.get(1)?))
        ).unwrap();
        assert_eq!(session, expected);
        assert_eq!(source, expected);
    }
}

#[test]
fn binding_one_missing_session_leaves_its_cross_client_namesake_unassigned() {
    let a = Archive::new();
    assert_eq!(a.json(&["workspace", "list"])["total"], 0);
    assert_eq!(a.json(&["workspace", "list", "--missing"])["total"], 2);
    let missing = a.json(&["workspace", "list", "--missing", "--agent", "codex"]);
    assert_eq!(missing["total"], 1);
    assert_eq!(missing["sessions"][0]["session_id"], MISSING);
    for id in ["shared", "codex:sh", "codex:shared-n", "absent"] {
        a.reject(&["workspace", "bind", id, "--cwd", TARGET]);
    }
    for cwd in ["both", "unknown", "  "] {
        a.reject(&["workspace", "bind", MISSING, "--cwd", cwd]);
    }
    assert_eq!(a.json(&["workspace", "list"])["total"], 0);
    let bound = a.bind(MISSING, "reader");
    assert_eq!(bound["session_id"], MISSING);
    assert_eq!(bound["title"], TOPIC);
    assert_eq!(bound["original_cwd"], "");
    assert_eq!(bound["cwd"], TARGET);
    for key in ["bound", "can_undo", "available"] {
        assert_eq!(bound[key], true, "{bound}");
    }
    let list = a.json(&["workspace", "list"]);
    assert_eq!(list["total"], 1);
    assert_eq!(list["sessions"][0], bound);
    let rest = a.json(&["workspace", "list", "--missing"]);
    assert_eq!(rest["total"], 1);
    assert_eq!(rest["sessions"][0]["session_id"], "claude:shared");
    let report = a.json(&["report"]);
    for (agent, unassigned, overrides) in [("codex", 0, 1), ("claude", 1, 0)] {
        let health = &report["health"][agent];
        assert_eq!(health["missing_cwd"], 1, "{health}");
        assert_eq!(health["unassigned"], unassigned);
        assert_eq!(health["workspace_overrides"], overrides);
    }
    let hits = a.json(&["search", TOPIC, "--cwd", "reader"]);
    assert_eq!(hits["hits"].as_array().unwrap().len(), 1);
    assert_eq!(hits["hits"][0]["canonical_id"], MISSING);
    assert_eq!(hits["hits"][0]["cwd"], TARGET);
    assert_eq!(hits["hits"][0]["original_cwd"], "");
    assert_eq!(hits["hits"][0]["cwd_boost"], 1.15);
    let context = a.json(&["context", "--cwd", "reader"]);
    assert_eq!(context["sessions"][0]["original_cwd"], "");
    assert_eq!(context["sessions"][0]["cwd"], TARGET);
    a.assert_source_cwd(MISSING, "");
}

#[test]
fn general_is_an_explicit_decision_not_an_unassigned_or_project_session() {
    let a = Archive::new();
    let id = "claude:shared";
    a.reject(&["workspace", "general", "shared"]);
    let item = a.json(&["workspace", "general", id]);
    assert_eq!(item["bound"], true);
    assert_eq!(item["general"], true);
    assert_eq!(item["cwd"], "");
    assert_eq!(item["original_cwd"], "");
    assert_eq!(a.json(&["workspace", "list"])["sessions"][0], item);
    for command in [
        &["workspace", "list", "--missing", "--agent", "claude"][..],
        &["workspace", "review", "--agent", "claude"],
    ] {
        assert_eq!(a.json(command)["sessions"], json!([]));
    }
    let health = &a.json(&["report"])["health"]["claude"];
    assert_eq!(health["missing_cwd"], 1);
    assert_eq!(health["unassigned"], 0);
    assert_eq!(health["workspace_overrides"], 1);
    assert_eq!(health["general"], 1);
    assert!(a.cli(&["report"]).contains("含通用对话 1"));
    let preview = a.cli(&["search", TOPIC, "--agent", "claude"]);
    assert!(preview.contains("通用对话（手动指定）"), "{preview}");
    assert!(preview.contains(id));
    assert_eq!(a.json(&["workspace", "undo", id])["general"], false);
    assert_eq!(a.json(&["workspace", "list", "--missing"])["total"], 2);
}

#[test]
fn general_overrides_a_source_and_preserves_undo_across_rebuild_and_rebinding() {
    let a = Archive::new();
    let path = a.0.path().join("kb/_system/workspaces.json");
    let state = || serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
    a.bind(KNOWN, TARGET);
    assert_eq!(state()["version"], 1);
    let mark = || a.json(&["workspace", "general", KNOWN]);
    assert_eq!(mark()["original_cwd"], ORIGINAL);
    assert_eq!(mark()["general"], true);
    assert_eq!(state()["version"], 2);
    assert_eq!(state()["bindings"][KNOWN]["cwd"], "general");
    a.cli(&["build", "--force"]);
    a.assert_source_cwd(KNOWN, ORIGINAL);
    for project in ["both", TARGET, ORIGINAL, "desktop", "/"] {
        let rows = a.json(&["search", TOPIC, "--cwd", project]);
        assert!(!rows["hits"].to_string().contains(KNOWN), "{rows}");
    }
    assert!(a.cli(&["show", KNOWN]).contains("通用对话"));
    assert_eq!(a.json(&["workspace", "undo", KNOWN])["cwd"], TARGET);
    assert_eq!(state()["version"], 1);
    mark();
    assert_eq!(a.json(&["workspace", "unbind", KNOWN])["cwd"], ORIGINAL);
    assert_eq!(state()["version"], 2);
    assert_eq!(state()["bindings"][KNOWN]["previous"], "general");
    assert_eq!(a.json(&["workspace", "undo", KNOWN])["general"], true);
    a.reject(&["workspace", "undo", KNOWN]);
    assert_eq!(a.bind(KNOWN, TARGET)["general"], false);
    assert_eq!(a.json(&["workspace", "undo", KNOWN])["general"], true);
}

#[test]
fn general_requires_an_explicit_valid_marker_and_version() {
    let a = Archive::new();
    let path = a.0.path().join("kb/_system/workspaces.json");
    for (version, cwd) in [
        (1, json!("general")),
        (2, json!("")),
        (2, json!("GENERAL")),
        (2, json!(true)),
        (2, json!({"general":null})),
        (3, json!("general")),
    ] {
        let broken = json!({"version":version,"bindings":{
            KNOWN:{"cwd":cwd,"previous":null,"can_undo":true}
        }})
        .to_string();
        fs::write(&path, &broken).unwrap();
        a.reject(&["workspace", "general", KNOWN]);
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
    }
}

#[test]
fn directory_links_are_explicit_read_only_and_respect_effective_directories() {
    let a = Archive::new();
    let related = |cwd: &str| a.json(&["workspace", "related", "--cwd", cwd]);
    let initial = related("reader");
    assert_eq!(initial["total"], 1);
    assert_eq!(
        initial["candidates"][0],
        json!({
            "cwd":ORIGINAL,"aliases":["both"],"rebindings":0,"source_copies":0,"sessions":2
        })
    );
    assert_eq!(related("/somewhere/desktop")["total"], 0);
    assert_eq!(related("/work/reader-old")["total"], 0);
    for name in ["unknown", "", "/", "/tmp/reader"] {
        a.reject(&["workspace", "related", "--cwd", name]);
    }
    assert!(!a.0.path().join("kb/_system/workspaces.json").exists());
    a.bind(KNOWN, TARGET);
    a.bind("claude:shared", "/work/reader/plugin");
    a.bind(MISSING, "/work/reader-old");
    let after = related(TARGET);
    assert_eq!(after["candidates"][0]["rebindings"], 1);
    assert_eq!(after["candidates"][0]["sessions"], 1);
    let both = related("both");
    assert_eq!(both["total"], 2);
    assert!(both["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["rebindings"] == 1));
    assert_eq!(related(ORIGINAL)["candidates"][0]["sessions"], 2);
    let claude = a.json(&[
        "workspace",
        "related",
        "--cwd",
        ORIGINAL,
        "--agent",
        "claude",
    ]);
    assert_eq!(claude["candidates"][0]["sessions"], 1);
    assert_eq!(claude["candidates"][0]["rebindings"], 0);
    let hits = a.json(&["search", TOPIC, "--cwd", ORIGINAL]);
    assert_eq!(hits["hits"].as_array().unwrap().len(), 1);
    assert_eq!(hits["hits"][0]["canonical_id"], "codex:peer");
    a.bind(KNOWN, "/new/location");
    assert_eq!(related("/new/location")["candidates"][0]["cwd"], ORIGINAL);
    assert_eq!(related(TARGET)["total"], 1, "must not link transitively");
    a.cli(&["workspace", "general", KNOWN]);
    assert_eq!(related("/new/location")["total"], 0);
}

#[test]
fn multiple_copies_of_one_session_provide_one_move_hint() {
    let a = Archive::new();
    let codex = a.0.path().join("codex");
    let text = fs::read_to_string(codex.join("rollout-peer.jsonl")).unwrap();
    for suffix in ["z1", "z2"] {
        fs::write(
            codex.join(format!("rollout-{suffix}.jsonl")),
            text.replace(ORIGINAL, "/old/location"),
        )
        .unwrap();
    }
    a.cli(&["build"]);
    let hints = || a.json(&["workspace", "related", "--cwd", "/old/location"]);
    assert_eq!(hints()["candidates"][0]["cwd"], ORIGINAL);
    assert_eq!(hints()["candidates"][0]["source_copies"], 1);
    a.cli(&["workspace", "general", "codex:peer"]);
    assert_eq!(hints()["total"], 0);
}

#[test]
fn manual_scope_precedes_pagination_and_does_not_bypass_other_filters() {
    let a = Archive::new();
    a.bind(KNOWN, TARGET);
    a.bind(MISSING, "/work/reader/nested");
    a.bind("claude:shared", TARGET);
    a.bind("codex:peer", "/work/reader-old");
    for query in ["", TOPIC] {
        let search = |alias: &str, page: &str, limit: &str| {
            a.json(&[
                "search", query, "--cwd", alias, "--agent", "codex", "--offset", page, "--limit",
                limit,
            ])["hits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["canonical_id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let ids = search("reader", "0", "10");
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().any(|id| id == KNOWN));
        assert!(ids.iter().any(|id| id == MISSING));
        assert_eq!(search("both", "0", "1"), ids[..1]);
        assert_eq!(search(TARGET, "1", "1"), ids[1..]);
        assert!(search(ORIGINAL, "0", "10").is_empty());
        assert!(
            a.json(&["search", query, "--cwd", TARGET, "--tag", "notpresent"])["hits"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn rebinding_and_unbinding_are_undoable_once_and_same_value_is_a_noop() {
    let a = Archive::new();
    let first = a.bind("shared-next", "/work/previous");
    assert_eq!(first["session_id"], KNOWN);
    assert_eq!(first["original_cwd"], ORIGINAL);
    a.bind(KNOWN, TARGET);
    a.bind(KNOWN, TARGET);
    let undone = a.json(&["workspace", "undo", KNOWN]);
    assert_eq!(undone["cwd"], "/work/previous");
    assert_eq!(undone["bound"], true);
    assert_eq!(undone["can_undo"], false);
    a.reject(&["workspace", "undo", KNOWN]);
    assert_eq!(a.json(&["workspace", "list"])["sessions"][0], undone);
    let reset = a.json(&["workspace", "unbind", KNOWN]);
    assert_eq!(reset["cwd"], ORIGINAL);
    assert_eq!(reset["bound"], false);
    assert_eq!(reset["can_undo"], true);
    assert_eq!(a.json(&["workspace", "list"])["total"], 0);
    assert_eq!(a.json(&["workspace", "undo", KNOWN]), undone);
    a.assert_source_cwd(KNOWN, ORIGINAL);
}

#[test]
fn relative_and_home_paths_resolve_against_the_isolated_process() {
    let a = Archive::new();
    let name = "测试目录";
    fs::create_dir(a.0.path().join(name)).unwrap();
    let relative = a.bind(MISSING, "./测试目录");
    let path = Path::new(relative["cwd"].as_str().unwrap());
    assert!(path.is_absolute() && path.ends_with(name), "{relative}");
    assert_eq!(
        path.canonicalize().unwrap(),
        a.0.path().join(name).canonicalize().unwrap()
    );
    #[cfg(unix)]
    assert_eq!(a.bind(MISSING, "~/测试目录")["cwd"], relative["cwd"]);
    let undone = a.json(&["workspace", "undo", MISSING]);
    assert_eq!(undone["bound"], false);
    assert_eq!(a.json(&["workspace", "list", "--missing"])["total"], 2);
}

#[test]
fn rebuilding_keeps_overrides_and_deleted_sessions_are_not_searchable() {
    let a = Archive::new();
    a.bind(MISSING, TARGET);
    codex(a.0.path(), "shared", "/recovered/source");
    for args in [&["build"][..], &["build", "--force"]] {
        a.cli(args);
        let result = a.json(&["search", "--cwd", TARGET]);
        let hit = &result["hits"][0];
        assert_eq!(hit["canonical_id"], MISSING);
        assert_eq!(hit["cwd"], TARGET);
        assert_eq!(hit["original_cwd"], "/recovered/source");
        a.assert_source_cwd(MISSING, "/recovered/source");
    }
    fs::remove_file(a.0.path().join("codex/rollout-shared.jsonl")).unwrap();
    a.cli(&["build"]);
    let list = a.json(&["workspace", "list"]);
    assert_eq!(list["total"], 1);
    assert_eq!(list["sessions"][0]["session_id"], MISSING);
    assert_eq!(list["sessions"][0]["available"], false);
    assert_eq!(a.json(&["search", "--cwd", TARGET])["hits"], json!([]));
    assert_eq!(
        a.json(&["report"])["health"]["codex"]["workspace_overrides"],
        0
    );
    a.reject(&["workspace", "bind", MISSING, "--cwd", ORIGINAL]);
    // The unavailable ID is still a prefix of KNOWN, whose original path must survive.
    let off = a.json(&["workspace", "unbind", MISSING]);
    assert_eq!(off["available"], false);
    assert_eq!(off["bound"], false);
    let restored = a.json(&["workspace", "undo", MISSING]);
    assert_eq!(restored["available"], false);
    assert_eq!(restored["cwd"], TARGET);
    assert_eq!(a.json(&["search", "--cwd", TARGET])["hits"], json!([]));
    codex(a.0.path(), "shared", "");
    a.cli(&["build"]);
    assert_eq!(
        a.json(&["context", "--cwd", TARGET])["sessions"][0]["session_id"],
        MISSING
    );
}

#[test]
fn invalid_workspace_file_cannot_be_silently_replaced() {
    let a = Archive::new();
    a.bind(MISSING, TARGET);
    let path = a.0.path().join("kb/_system/workspaces.json");
    let saved = fs::read(&path).unwrap();
    let broken = &saved[..saved.len() / 2];
    fs::write(&path, broken).unwrap();
    for args in [
        &["workspace", "list"][..],
        &["workspace", "bind", KNOWN, "--cwd", TARGET],
        &["workspace", "unbind", MISSING],
        &["workspace", "undo", MISSING],
        &["search", "--cwd", ORIGINAL],
        &["show", KNOWN],
        &["context", "--cwd", TARGET],
        &["report"],
    ] {
        a.reject(args);
        assert_eq!(fs::read(&path).unwrap(), broken);
    }
    let lint = engram::builder::run_lint(&a.0.path().join("kb")).unwrap();
    assert_eq!(lint.structural_errors, 1);
    assert_eq!(lint.issues[0].file, "_system/workspaces.json");
    fs::write(&path, saved).unwrap();
    assert_eq!(a.json(&["workspace", "list"])["sessions"][0]["cwd"], TARGET);
}

#[test]
fn binding_rejects_credentials_unsafe_paths_and_duplicate_entries_without_writing() {
    let a = Archive::new();
    let path = a.0.path().join("kb/_system/workspaces.json");
    for cwd in [
        "/work/../../other",
        "/tmp/dir\nother",
        "/work/password=MossValue73!",
    ] {
        a.reject(&["workspace", "bind", KNOWN, "--cwd", cwd]);
        assert!(!path.exists());
    }
    let item = r#""codex:shared":{"cwd":"/work","previous":null,"can_undo":true}"#;
    let broken = format!(r#"{{"version":1,"bindings":{{{item},{item}}}}}"#);
    fs::write(&path, &broken).unwrap();
    a.reject(&["workspace", "bind", KNOWN, "--cwd", TARGET]);
    assert_eq!(fs::read_to_string(&path).unwrap(), broken);
}

#[test]
fn running_mcp_and_cli_see_the_same_binding_changes_without_a_refresh() {
    let a = Archive::new();
    a.bind(KNOWN, TARGET);
    let mut server = a
        .command(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut input = server.stdin.take().unwrap();
        let mut output = BufReader::new(server.stdout.take().unwrap());
        let mut id = 0;
        let mut rpc = |method: &str, params: Value| {
            id += 1;
            let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
            writeln!(input, "{request}").unwrap();
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(reply["id"], id);
            assert!(reply["error"].is_null(), "{reply}");
            if method == "initialize" {
                let ready = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
                writeln!(input, "{ready}").unwrap();
            }
            reply["result"].clone()
        };
        rpc("initialize", json!({"protocolVersion":"2025-03-26"}));
        let listed = rpc("tools/list", json!({}));
        let tools = listed["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 10);
        assert!(tools.iter().any(|t| t["name"] == "engram_recall"));
        assert!(tools.iter().any(|t| t["name"] == "engram_decisions"));
        assert!(tools.iter().any(|t| t["name"] == "engram_inbox"));
        assert!(tools
            .iter()
            .all(|t| !t["name"].as_str().unwrap().contains("workspace")));
        let mut call = |name: &str, arguments: Value| {
            let result = rpc("tools/call", json!({"name":name,"arguments":arguments}));
            assert_eq!(result["isError"], false, "{result}");
            result["content"][0]["text"].as_str().unwrap().to_owned()
        };
        for (operation, effective) in [
            (None, TARGET),
            (Some("unbind"), ORIGINAL),
            (Some("undo"), TARGET),
        ] {
            if let Some(op) = operation {
                a.json(&["workspace", op, KNOWN]);
            }
            let status: Value = serde_json::from_str(&call("engram_status", json!({}))).unwrap();
            let health = &status["health"]["codex"];
            assert_eq!(
                health["workspace_overrides"],
                usize::from(effective == TARGET)
            );
            assert_eq!(health["unassigned"], 1);
            assert_eq!(status["has_unindexed_changes"], false);
            for text in [
                a.cli(&["show", KNOWN]),
                call("engram_show", json!({"session_id":KNOWN})),
            ] {
                assert!(text.contains(effective), "{text}");
                assert_eq!(text.contains(TARGET), effective == TARGET, "{text}");
            }
            for cwd in [ORIGINAL, TARGET] {
                // Some binding states put both sessions in one workspace.
                let search = call("engram_search", json!({"query":TOPIC,"cwd":cwd,"limit":2}));
                let context = call("engram_context", json!({"cwd":cwd}));
                for text in [
                    search,
                    context,
                    a.cli(&["search", "--cwd", cwd]),
                    a.cli(&["context", "--cwd", cwd]),
                ] {
                    assert_eq!(text.contains(KNOWN), cwd == effective, "{text}");
                    assert_eq!(text.contains("codex:peer"), cwd == ORIGINAL, "{text}");
                }
            }
        }
    }
    assert!(server.wait().unwrap().success());
}

#[test]
fn cross_client_copy_hints_are_explicit_direct_and_respect_manual_opt_out() {
    let a = Archive::new();
    let root = a.0.path();
    let prompt = "Compare the rollout notes and identify which migration requires a manual review.";
    let reply="The archived rollout notes require review of the database checkpoint before copying a workspace.";
    let meta = json!({"type":"session_meta","timestamp":1765000000,"payload":{"id":"imported","cwd":"/projects/new"}});
    let user = json!({"type":"response_item","timestamp":1765000001,"payload":{"type":"message","role":"user","content":prompt}});
    let assistant = json!({"type":"response_item","timestamp":1765000002,"payload":{"type":"message","role":"assistant","content":reply}});
    fs::write(
        root.join("codex/rollout-imported.jsonl"),
        format!("{meta}\n{user}\n{assistant}\n"),
    )
    .unwrap();
    let cfg_path = root.join("config.json");
    let mut cfg = Config::load(Some(&cfg_path)).unwrap();
    for (id, cwd, answer) in [
        ("old", "/projects/old", reply.to_owned()),
        (
            "other",
            "/projects/other",
            reply.replace("review", "revert"),
        ),
    ] {
        let mut data = String::new();
        for (i, (role, body)) in [("user", prompt), ("assistant", answer.as_str())]
            .into_iter()
            .enumerate()
        {
            let row = json!({"type":role,"timestamp":1765000001+i,"sessionId":id,"cwd":cwd,"message":{"role":role,"content":body}});
            data.push_str(&format!("{row}\n"));
        }
        let log = root.join(format!("{id}.jsonl"));
        fs::write(&log, data).unwrap();
        cfg.sources.push(engram::config::SourceConfig {
            agent: "claude".into(),
            root: log.to_str().unwrap().to_owned(),
        });
    }
    cfg.save(Some(&cfg_path)).unwrap();
    a.cli(&["build", "--quiet"]);
    let args = ["workspace", "related", "--cwd", "/projects/new"];
    assert_eq!(a.json(&args)["total"], 0);
    let hints = || a.json(&[&args[..], &["--copies"]].concat());
    let db = Database::open_readonly(&root.join("kb")).unwrap();
    assert_eq!(db.count_sessions().unwrap(), 7);
    drop(db);
    let hit = hints();
    assert_eq!(hit["total"], 1, "{hit}");
    assert_eq!(hit["candidates"][0]["cwd"], "/projects/old");
    assert_eq!(hit["candidates"][0]["cross_client_copies"], 1);
    assert!(!hit.to_string().contains(prompt));
    a.cli(&["workspace", "general", "codex:imported"]);
    assert_eq!(hints()["total"], 0);
}
