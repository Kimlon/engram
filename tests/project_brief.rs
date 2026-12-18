use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, GateConfig, SourceConfig};
use engram::extract::est_tokens;
use engram::mcp::handle_rpc_checked;
use engram::recall::{candidate_kind, project_brief, project_context, show_at, SearchOptions};
use serde_json::json;
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

const UPDATE: &str = "改一下，AtlasCache 默认关闭。";
const NOTE: &str = "任一关键词匹配继续保持手动开启。";

fn archive() -> (TempDir, Config, SearchOptions) {
    let dir = TempDir::new().unwrap();
    let sessions = dir.path().join("sessions");
    let cwd = dir.path().join("app");
    fs::create_dir(&sessions).unwrap();
    fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    fs::write(cwd.join("package.json"), r#"{"version":"2.1.4"}"#).unwrap();
    let session = |id: &str, folder: &Path, order: u64, rows: &[(&str, &str)]| {
        let start = 1_796_083_200 + order * 600;
        let mut lines = vec![json!({"type":"session_meta","timestamp":start,
            "payload":{"session_id":id,"cwd":folder}})
        .to_string()];
        for (i, &(kind, text)) in rows.iter().enumerate() {
            let role = if kind == "user" { "user" } else { "assistant" };
            lines.push(
                json!({"type":"response_item","timestamp":start+i as u64+1,
                "payload":{"type":"message","role":role,"phase":kind,"content":text}})
                .to_string(),
            );
        }
        fs::write(
            sessions.join(format!("rollout-{id}.jsonl")),
            lines.join("\n") + "\n",
        )
        .unwrap();
    };
    session(
        "old",
        &cwd,
        1,
        &[
            ("user", UPDATE),
            ("final_answer", "最终决定，AtlasCache 延迟预热。"),
        ],
    );
    session(
        "new",
        &cwd,
        2,
        &[
            ("user", NOTE),
            ("final_answer", "已按要求更新。"),
            ("user", UPDATE),
            ("commentary", "AtlasCache 正在验证 progress_only。"),
            (
                "final_answer",
                "本地测试通过。AtlasCache 真机尚未验证。已提交 479612d，更新 src/cache.rs。",
            ),
            ("user", "改一下，LogStream 改为 private_other_topic。"),
            ("final_answer", "LogStream 已经修复。"),
        ],
    );
    session(
        "verify",
        &cwd,
        3,
        &[
            ("user", "请确认 AtlasCache 的构建，password=DemoValue88!"),
            (
                "final_answer",
                "AtlasCache 已经通过编译，样本 DemoValue88! 需要清理。",
            ),
        ],
    );
    session(
        "outside",
        &cwd.with_file_name("app-demo"),
        4,
        &[
            ("user", "改一下，AtlasCache 默认开启，outside_only。"),
            ("final_answer", "已提交 badcafe。"),
        ],
    );
    let cfg = Config {
        kb_root: dir.path().join("kb").to_string_lossy().into_owned(),
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: sessions.to_string_lossy().into_owned(),
        }],
        gate: GateConfig {
            min_sessions: 1,
            min_compression: 0.0,
            min_payoff: 0.0,
            ..GateConfig::default()
        },
        ..Config::default()
    };
    cfg.save(Some(&dir.path().join("config.json"))).unwrap();
    let summary = run_build(&cfg, Path::new(&cfg.kb_root), &BuildOptions::default()).unwrap();
    assert_eq!(summary.sessions_total, 4, "{:?}", summary.warnings);
    let options = SearchOptions {
        cwd: Some(cwd.to_string_lossy().into_owned()),
        limit: 3,
        ..SearchOptions::default()
    };
    (dir, cfg, options)
}

#[test]
fn brief_combines_sessions_distinguishes_local_facts_and_preserves_exact_citations() {
    let (_dir, cfg, mut opts) = archive();
    let root = Path::new(&cfg.kb_root);
    let report = project_brief(&cfg, root, &opts, 2400).unwrap();
    let text = report.render(2400);
    let data = serde_json::to_value(report).unwrap();
    assert_eq!(data["current"]["version"], "2.1.4");
    assert_eq!(data["selected_sessions"], 3);
    assert!(text.find("2.1.4").unwrap() < text.find("历史摘录").unwrap());
    assert!(
        text.contains(NOTE) && text.contains("AtlasCache 真机尚未验证"),
        "{text}"
    );
    assert!(
        text.contains("479612d") && text.contains("延迟预热"),
        "{text}"
    );
    for private in ["outside_only", "badcafe", "progress_only", "DemoValue88!"] {
        assert!(
            !data.to_string().contains(private) && !text.contains(private),
            "{text}"
        );
    }
    let items = data["items"].as_array().unwrap();
    let updates = items
        .iter()
        .filter(|item| item["text"] == UPDATE)
        .collect::<Vec<_>>();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["session_id"], "codex:new");
    for item in items {
        let reference = item["reference"].as_str().unwrap();
        assert!(reference.contains('~') && text.contains(reference));
        assert!(item["date"].is_string() && item["ordered"] == true);
        let opened = show_at(
            root,
            item["session_id"].as_str().unwrap(),
            &reference.parse().unwrap(),
            1000,
        )
        .unwrap()
        .unwrap();
        assert!(
            opened.contains(item["text"].as_str().unwrap()),
            "{item}\n{opened}"
        );
    }
    opts.query = "AtlasCache".into();
    let focused = project_brief(&cfg, root, &opts, 2400).unwrap().render(2400);
    assert!(
        focused.contains(UPDATE) && focused.contains("479612d"),
        "{focused}"
    );
    assert!(
        !focused.contains("LogStream") && !focused.contains(NOTE),
        "{focused}"
    );
    opts.query = "outside_only".into();
    let miss = project_brief(&cfg, root, &opts, 1200).unwrap();
    let empty = serde_json::to_value(miss).unwrap();
    assert_eq!(empty["items"], json!([]));
    assert_eq!(empty["current"]["version"], "2.1.4");
    opts.cwd = Some("app".to_owned());
    let segment = project_brief(&cfg, root, &opts, 1200).unwrap();
    assert!(serde_json::to_value(segment).unwrap()["current"].is_null());
}

#[test]
fn unordered_quotes_keep_checked_references_without_inventing_a_timeline() {
    let (_dir, cfg, opts) = archive();
    let root = Path::new(&cfg.kb_root);
    let db = rusqlite::Connection::open(root.join("_system/engram.db")).unwrap();
    db.execute("UPDATE source_records SET timeline_json='[]'", [])
        .unwrap();
    let brief = project_brief(&cfg, root, &opts, 1200).unwrap();
    assert!(brief.render(1200).contains("时间和顺序未知"));
    for item in serde_json::to_value(brief).unwrap()["items"]
        .as_array()
        .unwrap()
    {
        assert!(item["date"].is_null() && item["ordered"] == false);
        let reference = item["reference"].as_str().unwrap().parse().unwrap();
        let opened = show_at(root, item["session_id"].as_str().unwrap(), &reference, 1000)
            .unwrap()
            .unwrap();
        assert!(
            opened.contains("已校验") && opened.contains(item["text"].as_str().unwrap()),
            "{opened}"
        );
    }
}

#[test]
fn budget_limits_keep_whole_references_and_prioritize_user_corrections() {
    let (_dir, cfg, mut opts) = archive();
    let root = Path::new(&cfg.kb_root);
    opts.query = "AtlasCache".into();
    let large = project_brief(&cfg, root, &opts, 1200).unwrap();
    for limit in [1, 35, 60, 90, 140, 200, 500, 1200] {
        let small = project_brief(&cfg, root, &opts, limit).unwrap();
        let text = small.render(limit);
        assert!(
            est_tokens(&text) <= limit && est_tokens(&large.render(limit)) <= limit,
            "{text}"
        );
        let data = serde_json::to_value(small).unwrap();
        for item in data["items"].as_array().unwrap() {
            assert!(text.contains(item["reference"].as_str().unwrap()), "{text}");
            assert!(text.contains(item["text"].as_str().unwrap()), "{text}");
        }
        if limit == 140 {
            assert_eq!(data["truncated"], true);
            assert!(
                text.contains(UPDATE) && text.contains("部分历史未显示"),
                "{text}"
            );
        }
    }
    assert!(project_brief(&cfg, root, &opts, 0).is_err());
    opts.cwd = None;
    assert!(project_brief(&cfg, root, &opts, 1200).is_err());
}

#[test]
fn brief_is_opt_in_and_shared_by_cli_and_mcp() {
    let (dir, cfg, opts) = archive();
    let root = Path::new(&cfg.kb_root);
    let cwd = opts.cwd.as_deref().unwrap();
    let standard = project_context(&cfg, root, &opts, 1200).unwrap();
    assert!(serde_json::to_value(standard)
        .unwrap()
        .get("current")
        .is_none());
    let cli = Command::new(env!("CARGO_BIN_EXE_engram"))
        .arg("--config")
        .arg(dir.path().join("config.json"))
        .args(["context", "--brief", "--cwd", cwd])
        .output()
        .unwrap();
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let rpc = handle_rpc_checked(
        &cfg,
        root,
        "tools/call",
        &json!({"name":"engram_context","arguments":{"cwd":cwd,"brief":true}}),
    )
    .unwrap();
    let text = rpc["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("2.1.4") && text.contains(NOTE), "{text}");
    assert_eq!(
        text.trim_end(),
        String::from_utf8(cli.stdout).unwrap().trim_end()
    );
}

#[test]
fn only_direct_durable_instructions_suggest_long_term_memory() {
    for (text, kind) in [
        ("以后请用中文回答。", "preference"),
        ("I prefer concise replies.", "preference"),
        (NOTE, "rule"),
        ("这个项目继续使用 SQLite。", "decision"),
        ("以后注意，强制迁移会导致丢失历史。", "pitfall"),
        ("每次完成后请运行测试。", "workflow"),
        ("目前这个项目只是自己在用。", "background"),
    ] {
        assert_eq!(candidate_kind(text), Some(kind), "{text}");
    }
    for transient in [
        "这次必须运行测试。",
        "以后使用 SQLite 吗？",
        "请核对这个版本。",
        "例如以后默认开启。",
        "临时决定继续使用 SQLite。",
        "> 以后始终用中文回答。",
        "Forget that I prefer concise replies.",
    ] {
        assert_eq!(candidate_kind(transient), None, "{transient}");
    }
}
