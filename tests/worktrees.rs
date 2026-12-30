//! Synthetic Git administration files and a disposable Codex archive. No
//! user repository, configured sources or existing KB needed. Git reads config only.
use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use engram::mcp::handle_rpc_checked;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    cfg: Config,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        // Match the spelling used by current_dir (avoid a verbatim UNC prefix).
        #[cfg(windows)]
        let root = tmp.path().to_owned();
        #[cfg(not(windows))]
        let root = tmp.path().canonicalize().unwrap();
        let main = root.join("main");
        let git = main.join(".git");
        for dir in ["objects", "refs", "worktrees"] {
            fs::create_dir_all(git.join(dir)).unwrap();
        }
        fs::write(git.join("config"), "[core]\n bare = false\n").unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        for (id, path) in [("a", "task A"), ("b", "main/.trees/b")] {
            let admin = git.join("worktrees").join(id);
            let tree = root.join(path);
            fs::create_dir_all(&admin).unwrap();
            fs::create_dir_all(&tree).unwrap();
            fs::write(admin.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
            fs::write(admin.join("commondir"), "../..\n").unwrap();
            let (target, back) = if id == "a" {
                // Git also supports relative worktree links.
                (
                    "../main/.git/worktrees/a".into(),
                    "../../../../task A/.git".into(),
                )
            } else {
                (
                    admin.display().to_string(),
                    tree.join(".git").display().to_string(),
                )
            };
            fs::write(tree.join(".git"), format!("gitdir: {target}\n")).unwrap();
            fs::write(admin.join("gitdir"), format!("{back}\n")).unwrap();
        }
        let logs = root.join("logs");
        fs::create_dir(&logs).unwrap();
        for (id, path) in [
            ("main", "main"),
            ("task", "task A"),
            ("child", "task A/src"),
            ("nested", "main/.trees/b"),
            ("other", "clone/main"),
            ("near", "task A2"),
        ] {
            let cwd = root.join(path);
            fs::create_dir_all(&cwd).unwrap();
            let meta =
                json!({"type":"session_meta","timestamp":1765000000,"payload":{"id":id,"cwd":cwd}});
            let prompt = json!({"type":"event_msg","timestamp":1765000001,"payload":{"type":"user_message","message":format!("ArchiveProbe {id}")}});
            let reply = json!({"type":"response_item","timestamp":1765000002,"payload":{"type":"message","role":"assistant","content":format!("ArchiveProbe {id} 真机重启尚未验证。")}});
            fs::write(
                logs.join(format!("rollout-{id}.jsonl")),
                format!("{meta}\n{prompt}\n{reply}\n"),
            )
            .unwrap();
        }
        let cfg: Config = serde_json::from_value(json!({
            "kb_root":root.join("kb"), "sources_only":true,
            "sources":[{"agent":"codex","root":logs}],
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0},
            "workspace_aliases":{"one":[root.join("task A")]}
        }))
        .unwrap();
        cfg.save(Some(&root.join("config.json"))).unwrap();
        let build = run_build(&cfg, Path::new(&cfg.kb_root), &BuildOptions::default()).unwrap();
        assert_eq!(build.sessions_total, 6);
        Self {
            _tmp: tmp,
            root,
            cfg,
        }
    }

    fn cli(&self, dir: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.root.join(dir))
            .env("HOME", &self.root)
            .arg("--config")
            .arg(self.root.join("config.json"))
            .args(args)
            .output()
            .unwrap()
    }

    fn hits(&self, dir: &str, cwd: &str, flags: &[&str]) -> Vec<String> {
        let out = self.cli(
            dir,
            &[
                &["search", "ArchiveProbe", "--json", "--cwd", cwd][..],
                flags,
            ]
            .concat(),
        );
        assert!(out.status.success(), "{out:?}");
        let data: Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut ids: Vec<_> = data["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                h["canonical_id"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("codex:")
                    .unwrap()
                    .to_owned()
            })
            .collect();
        ids.sort();
        ids
    }
}

#[test]
fn git_roots_share_only_registered_checkouts() {
    let f = Fixture::new();
    for tree in ["task A", "main", "main/.trees/b"] {
        assert_eq!(
            f.hits(tree, ".", &[]),
            ["child", "main", "nested", "task"],
            "{tree}"
        );
    }
    assert_eq!(f.hits("task A/src", ".", &[]), ["child"]);
    assert_eq!(f.hits("main", "one", &[]), ["child", "task"]);
    assert_eq!(f.hits("clone/main", ".", &[]), ["other"]);
    assert_eq!(f.hits("main", ".", &["--worktree-only"]), ["main"]);
    assert_eq!(
        f.hits("task A", ".", &["--worktree-only"]),
        ["child", "task"]
    );
}

#[test]
fn stale_and_one_way_links_do_not_widen_scope() {
    let f = Fixture::new();
    let admin = f.root.join("main/.git/worktrees/a");
    fs::write(admin.join("gitdir"), "../../../../clone/main/.git\n").unwrap();
    assert_eq!(f.hits("task A", ".", &[]), ["child", "task"]);
    assert_eq!(f.hits("main", ".", &[]), ["main", "nested"]);
    fs::write(admin.join("gitdir"), "../../../../task A/.git\n").unwrap();
    fs::write(admin.join("commondir"), "../../../..\n").unwrap();
    assert_eq!(f.hits("main", ".", &[]), ["main", "nested"]);
    fs::write(admin.join("commondir"), "../..\n").unwrap();
    assert_eq!(
        f.hits("main", ".", &[]),
        ["child", "main", "nested", "task"]
    );
    fs::write(admin.join("HEAD"), "invalid").unwrap();
    assert_eq!(f.hits("main", ".", &[]), ["main", "nested"]);
    assert_eq!(f.hits("task A", ".", &[]), ["child", "task"]);
    fs::write(admin.join("HEAD"), "a".repeat(40)).unwrap();
    assert_eq!(
        f.hits("main", ".", &[]),
        ["child", "main", "nested", "task"]
    );
    fs::remove_file(f.root.join("task A/.git")).unwrap();
    assert_eq!(f.hits("main", ".", &[]), ["main", "nested"]);
}

#[test]
fn mcp_scope_is_per_call_and_validated() {
    let f = Fixture::new();
    let call = |name, args| {
        handle_rpc_checked(
            &f.cfg,
            Path::new(&f.cfg.kb_root),
            "tools/call",
            &json!({"name":name,"arguments":args}),
        )
    };
    let path = f.root.join("task A");
    for name in [
        "engram_search",
        "engram_context",
        "engram_recall",
        "engram_decisions",
        "engram_inbox",
    ] {
        let mut args = json!({"cwd":path,"query":"ArchiveProbe"});
        if name == "engram_recall" {
            args["intent"] = json!("decisions");
        } else {
            args["limit"] = json!(6);
        }
        for only in [true, false] {
            args["worktree_only"] = json!(only);
            let result = call(name, args.clone()).unwrap();
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.contains("codex:task"), "{name}: {text}");
            assert_eq!(text.contains("codex:main"), !only, "{name}: {text}");
            assert!(!text.contains("codex:other"), "{name}: {text}");
        }
        args["worktree_only"] = json!("yes");
        assert_eq!(call(name, args).unwrap_err().code, -32602);
    }
    assert_eq!(
        call(
            "engram_search",
            json!({"query":"ArchiveProbe","worktree_only":true})
        )
        .unwrap_err()
        .code,
        -32602
    );
}

#[test]
fn follow_up_search_and_reflection_use_the_same_checkout_scope_as_the_request() {
    let f = Fixture::new();
    for (args, mut params) in [
        (
            &["recall", "平板黑屏", "--rewrite", "ArchiveProbe main"][..],
            json!({"query":"平板黑屏","rewrites":["ArchiveProbe main"]}),
        ),
        (
            &["recall", "ArchiveProbe", "--intent", "reflect"],
            json!({"query":"ArchiveProbe","intent":"reflect"}),
        ),
    ] {
        params["cwd"] = json!(f.root.join("task A"));
        for only in [false, true, false] {
            let mut options = args.to_vec();
            if only {
                options.push("--worktree-only");
            }
            let cli = f.cli("task A", &options);
            assert!(cli.status.success(), "{cli:?}");
            let text = String::from_utf8(cli.stdout).unwrap();
            params["worktree_only"] = json!(only);
            let result = handle_rpc_checked(
                &f.cfg,
                Path::new(&f.cfg.kb_root),
                "tools/call",
                &json!({"name":"engram_recall","arguments":params}),
            )
            .unwrap();
            assert_eq!(
                result["content"][0]["text"].as_str().unwrap().trim_end(),
                text.trim_end()
            );
            assert_eq!(text.contains("codex:main"), !only, "{text}");
            assert!(
                !text.contains("codex:other") && !text.contains("codex:near"),
                "{text}"
            );
            if !only {
                assert!(
                    text.contains(f.root.join("main").to_str().unwrap()),
                    "{text}"
                );
            }
        }
    }
}

#[test]
fn cli_resume_preview_and_fingerprint_use_the_selected_scope() {
    let f = Fixture::new();
    fs::write(f.root.join("task A/package.json"), r#"{"version":"1.2.3"}"#).unwrap();
    let run = |args: &[&str]| {
        let out = f.cli("task A", args);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let brief = run(&["recall"]);
    assert!(
        brief.contains("codex:main") && brief.contains("1.2.3"),
        "{brief}"
    );
    let only = run(&["recall", "--worktree-only"]);
    assert!(
        only.contains("codex:task") && !only.contains("codex:main"),
        "{only}"
    );
    let preview = run(&["recall", "main", "--intent", "search"]);
    assert!(preview.contains("codex:main"), "{preview}");
    let single = run(&["recall", "main", "--intent", "search", "--worktree-only"]);
    assert!(!single.contains("codex:main"), "{single}");
    let measured = |args: &[&str]| serde_json::from_str::<Value>(&run(args)).unwrap();
    let first = measured(&["recall", "MissingSymbol001", "--measure"]);
    let token = first["usage"]["fingerprint"].as_str().unwrap();
    let next = measured(&[
        "recall",
        "MissingSymbol001",
        "--worktree-only",
        "--if-known",
        token,
    ]);
    assert_eq!(first["text"], next["text"]);
    assert_eq!(next["usage"]["unchanged"], false);
}

#[test]
fn explicit_bindings_win_and_config_cannot_be_widened_by_a_call() {
    let mut f = Fixture::new();
    for args in [
        &["workspace", "general", "codex:main"][..],
        &["workspace", "bind", "codex:near", "--cwd", "."],
    ] {
        let out = f.cli("task A", args);
        assert!(out.status.success(), "{out:?}");
    }
    assert_eq!(
        f.hits("main", ".", &[]),
        ["child", "near", "nested", "task"]
    );
    let fingerprint = f.cfg.pipeline_fingerprint();
    f.cfg.worktree_only = true;
    assert_eq!(f.cfg.pipeline_fingerprint(), fingerprint);
    f.cfg.save(Some(&f.root.join("config.json"))).unwrap();
    assert!(f.hits("main", ".", &[]).is_empty());
    let result = handle_rpc_checked(&f.cfg, Path::new(&f.cfg.kb_root), "tools/call",
        &json!({"name":"engram_search","arguments":{"cwd":f.root.join("task A"),"query":"ArchiveProbe","limit":6,"worktree_only":false}})).unwrap();
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("codex:near") && !text.contains("codex:nested"),
        "{text}"
    );
    for args in [
        &["search", "ArchiveProbe", "--worktree-only"][..],
        &["context", "--cwd", "one", "--worktree-only"],
        &["inbox", "--cwd", "fragment", "--worktree-only"],
    ] {
        let out = f.cli("main", args);
        assert!(
            !out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains("--worktree-only requires"),
            "{out:?}"
        );
    }
}

#[test]
fn bare_or_redirected_repository_does_not_expose_its_parent() {
    let f = Fixture::new();
    let git = f.root.join("main/.git");
    fs::write(git.join("config.worktree"), "[core]\n bare = true\n").unwrap();
    fs::write(git.join("config"), "[extensions]\n worktreeConfig = true\n").unwrap();
    assert_eq!(f.hits("task A", ".", &[]), ["child", "task"]);
    fs::remove_file(git.join("config.worktree")).unwrap();
    fs::write(git.join("HEAD"), "").unwrap();
    fs::write(git.join("config"), "[core]\n bare = true\n").unwrap();
    assert_eq!(f.hits("task A", ".", &[]), ["child", "task"]);
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    for config in [
        "[core]\n bare = true\n",
        "[core]\n worktree = ../elsewhere\n",
        "[include]\n path = bare.cfg\n",
    ] {
        fs::write(git.join("bare.cfg"), "[core]\n bare = yes\n").unwrap();
        fs::write(git.join("config"), config).unwrap();
        assert_eq!(f.hits("task A", ".", &[]), ["child", "task"], "{config}");
    }
}

#[test]
fn eval_diagnoses_misses_in_the_same_scope_as_search() {
    let f = Fixture::new();
    let path = f.root.join("task A");
    let cases = json!({"version":1,"cases":[
        {"id":"hit","cwd":path,"query":"ArchiveProbe","expected":["codex:main"]},
        {"id":"miss","cwd":path,"query":"MissingCountProof","expected":["codex:main"]},
        {"id":"other","cwd":path,"query":"MissingCountProof","expected":["codex:other"]}
    ]});
    fs::write(f.root.join("cases.json"), cases.to_string()).unwrap();
    let out = f.cli("", &["eval", "cases.json", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["cases"][0]["outcome"], "ok");
    assert_eq!(data["cases"][1]["outcome"], "not_top5");
    assert_eq!(data["cases"][2]["outcome"], "out_of_scope");
}

#[test]
fn checkpoints_follow_the_resolved_set_of_checkouts() {
    let f = Fixture::new();
    let inbox = |dir, args: &[&str]| {
        let out = f.cli(dir, &[&["inbox", "--json"][..], args].concat());
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(inbox("main", &["--checkpoint"])["has_checkpoint"], true);
    assert_eq!(
        inbox("task A", &["--since-last"])["coverage"]["has_checkpoint"],
        true
    );
    assert_eq!(
        inbox("main", &["--since-last", "--worktree-only"])["coverage"]["has_checkpoint"],
        false
    );
    fs::remove_file(f.root.join("task A/.git")).unwrap();
    assert_eq!(
        inbox("main", &["--since-last"])["coverage"]["has_checkpoint"],
        false
    );
}

#[test]
fn mcp_checks_tool_and_allowed_keys_before_worktree_arguments() {
    let f = Fixture::new();
    let error = |name, args| {
        let error = handle_rpc_checked(
            &f.cfg,
            Path::new(&f.cfg.kb_root),
            "tools/call",
            &json!({"name":name, "arguments":args}),
        )
        .unwrap_err();
        assert_eq!(error.code, -32602);
        error.message
    };
    for value in [json!(true), json!("yes"), Value::Null] {
        let args = json!({"worktree_only":value});
        for name in [
            "engram_status",
            "engram_refresh",
            "engram_show",
            "engram_read_topic",
            "engram_related",
        ] {
            assert_eq!(
                error(name, args.clone()),
                "unknown parameter `worktree_only`"
            );
        }
        assert_eq!(
            error("engram_unknown", args),
            "unknown tool: engram_unknown"
        );
        for name in [
            "engram_recall",
            "engram_search",
            "engram_context",
            "engram_decisions",
            "engram_inbox",
        ] {
            assert_eq!(
                error(name, json!({"worktree_only":value,"extra":true})),
                "unknown parameter `extra`"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn reuse_git_configuration_within_a_command() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let git = f.root.join("git");
    let log = f.root.join("count");
    // Count only configuration reads, passing the actual checks through to Git.
    fs::write(
        &git,
        r#"#!/bin/sh
for arg in "$@"; do
    if [ "$arg" = config ]; then echo config >> "$HOME/count"; break; fi
done
PATH="$ORIGINAL_PATH" exec git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
    let project = f.root.join("main");
    let suite = json!({"version":1,"cases":[
        {"id":"hit","cwd":project,"query":"ArchiveProbe","expected":["codex:task"]},
        {"id":"miss","cwd":project,"query":"MissingCountProof","expected":["codex:task"]},
        {"id":"peer","cwd":f.root.join("task A"),"query":"ArchiveProbe","expected":["codex:main"]}
    ]});
    fs::write(f.root.join("cases.json"), suite.to_string()).unwrap();
    let count = |args: &[&str]| {
        fs::write(&log, "").unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(&project)
            .env("HOME", &f.root)
            .env("ORIGINAL_PATH", std::env::var_os("PATH").unwrap())
            .env("PATH", &f.root)
            .arg("--config")
            .arg(f.root.join("config.json"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        fs::read_to_string(&log).unwrap().lines().count()
    };
    let measurements = [
        count(&["recall", "ArchiveProbe", "--measure"]),
        count(&["inbox", "--checkpoint"]),
        count(&["inbox", "--since-last"]),
        count(&[
            "savings",
            "--query",
            "ArchiveProbe",
            "--query",
            "MissingCountProof",
        ]),
        count(&["eval", "../cases.json", "--json"]),
    ];
    assert_eq!(measurements, [1; 5]);
    fs::write(
        project.join(".git/config.worktree"),
        "[core]\n bare=false\n",
    )
    .unwrap();
    assert_eq!(count(&["inbox", "--since-last"]), 2);
}
