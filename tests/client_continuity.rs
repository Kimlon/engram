use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::recall::{run_search, SearchOptions};
use engram::{adapters, bindings, privacy};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const CWD: &str = "/work/heron";

fn config(root: &Path) -> Config {
    Config {
        kb_root: root.join("kb").to_string_lossy().into_owned(),
        sources_only: true,
        sources: ["codex", "gemini"]
            .map(|agent| SourceConfig {
                agent: agent.to_string(),
                root: root.join(agent).to_string_lossy().into_owned(),
            })
            .into(),
        ..Config::default()
    }
}

fn codex(root: &Path, id: &str, metadata: Value, turns: &[Value]) -> PathBuf {
    let dir = root.join("codex");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("rollout-{id}.jsonl"));
    let mut rows = vec![json!({"type":"session_meta","timestamp":1765000000,"payload":metadata})];
    rows.extend(
        turns
            .iter()
            .map(|t| json!({"type":"turn_context","payload":t})),
    );
    rows.push(json!({"type":"event_msg","timestamp":1765000001,"payload":{
        "type":"user_message","message":"核对 HeronQueue","cwd":"/untrusted/event"}}));
    rows.push(json!({"type":"response_item","timestamp":1765000002,"payload":{
        "type":"message","role":"user","content":[{"type":"input_text","text":"核对 HeronQueue"}]}}));
    rows.push(
        json!({"type":"response_item","timestamp":1765000003,"payload":{
        "type":"message","role":"assistant","phase":"final_answer",
        "content":[{"type":"output_text","text":"HeronQueue 采用串行调度。"}]}}),
    );
    fs::write(
        &path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
    path
}

fn gemini(root: &Path, id: &str, cwd: &str) -> PathBuf {
    let dir = root.join("gemini").join(id);
    fs::create_dir_all(dir.join("chats")).unwrap();
    let marker = dir.join(".project_root");
    fs::write(&marker, cwd).unwrap();
    let data = json!({"sessionId":id,"projectHash":hex::encode(Sha256::digest(cwd)),
        "startTime":"2025-12-20T03:11:00Z","messages":[
        {"type":"user","content":"验证 HeronQueue。"},
        {"type":"gemini","content":"HeronQueue 回归测试已通过。"}
    ]});
    fs::write(dir.join("chats/session-demo.json"), data.to_string()).unwrap();
    marker
}

#[test]
fn gemini_review_accepts_legacy_ids_but_rejects_ambiguous_owners() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(root.path());
    let kb = Path::new(&cfg.kb_root);
    for id in ["legacy", "conflict", "worker"] {
        let marker = gemini(root.path(), id, CWD);
        let path = marker.with_file_name("chats").join("session-demo.json");
        let mut chat: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        if id == "conflict" {
            chat["session_id"] = json!("other");
        } else {
            let owner = chat.as_object_mut().unwrap().remove("sessionId").unwrap();
            chat["session_id"] = owner;
        }
        if id == "worker" {
            chat["kind"] = json!("subagent");
        }
        fs::write(path, chat.to_string()).unwrap();
    }
    run_build(&cfg, kb, &BuildOptions::default()).unwrap();
    let review = bindings::review(kb, None).unwrap();
    for (id, expected) in [
        ("gemini:legacy", "candidate"),
        ("gemini:conflict", "unavailable"),
        ("gemini:worker", "unavailable"),
    ] {
        let item = review.sessions.iter().find(|s| s.session_id == id).unwrap();
        assert_eq!(item.status, expected, "{id}");
        assert_eq!(
            item.cwd.as_deref(),
            (expected == "candidate").then_some(CWD)
        );
        assert!(!item.approved);
    }
}

#[test]
fn codex_review_distinguishes_negative_markers_from_child_rollouts() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(root.path());
    let kb = Path::new(&cfg.kb_root);
    for (id, source) in [
        ("false", json!({"subagent":false})),
        ("null", json!({"subagent":null})),
        ("object", json!({"subagent":{"thread_spawn":{}}})),
        ("true", json!({"subagent":true})),
        ("string", json!({"subagent":"review"})),
        ("child", json!("subagent")),
        ("unknown", json!({"subagent":1})),
    ] {
        codex(
            root.path(),
            id,
            json!({"id":id,"source":source}),
            &[json!({"cwd":CWD})],
        );
    }
    let duplicate = codex(
        root.path(),
        "duplicate",
        json!({"id":"duplicate","source":{"subagent":false}}),
        &[json!({"cwd":CWD})],
    );
    let contents = fs::read_to_string(&duplicate).unwrap();
    fs::write(
        duplicate,
        contents.replace(r#""subagent":false"#, r#""subagent":true,"subagent":false"#),
    )
    .unwrap();
    run_build(&cfg, kb, &BuildOptions::default()).unwrap();
    let review = bindings::review(kb, None).unwrap();
    // Child sessions never enter the index, even as unavailable candidates.
    assert_eq!(review.sessions.len(), 4);
    for (id, expected) in [
        ("codex:false", "candidate"),
        ("codex:null", "candidate"),
        ("codex:unknown", "unavailable"),
        ("codex:duplicate", "unavailable"),
    ] {
        let item = review.sessions.iter().find(|s| s.session_id == id).unwrap();
        assert_eq!(item.status, expected, "{id}");
        assert_eq!(
            item.cwd.as_deref(),
            (expected == "candidate").then_some(CWD)
        );
        assert!(!item.approved);
    }
}

#[test]
fn review_uses_verified_directories_only_and_keeps_client_identities_until_approval() {
    let root = tempfile::tempdir().unwrap();
    let path = codex(
        root.path(),
        "main",
        json!({"id":"shared","session_id":"parent"}),
        &[json!({"cwd":CWD}), json!({"cwd":format!("{CWD}/")})],
    );
    gemini(root.path(), "shared", CWD);
    let mut cfg = config(root.path());
    cfg.sources.push(SourceConfig {
        agent: "codex".into(),
        root: path.to_string_lossy().into_owned(),
    });
    let raw = adapters::discover(&cfg.sources, false);
    assert_eq!(raw.iter().map(|s| s.files.len()).sum::<usize>(), 3);
    let config = cfg.save(Some(&root.path().join("cfg.json"))).unwrap();
    let probe = Command::new(env!("CARGO_BIN_EXE_engram"))
        .arg("--config")
        .arg(config)
        .args(["probe", "--json"])
        .output()
        .unwrap();
    assert!(probe.status.success(), "{probe:?}");
    let report: Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(report["total_sessions"], 2);
    assert_eq!(report["sources"][0]["files"], 1);
    assert_eq!(report["sources"][2]["files"], 0);
    let kb = Path::new(&cfg.kb_root);
    assert_eq!(
        run_build(&cfg, kb, &BuildOptions::default())
            .unwrap()
            .sessions_total,
        2
    );
    let mut review = bindings::review(kb, None).unwrap();
    assert_eq!(review.sessions.len(), 2);
    for item in &mut review.sessions {
        assert_eq!(item.status, "candidate", "{}", item.session_id);
        assert!(!item.approved);
        assert_eq!(item.cwd.as_deref(), Some(CWD));
        assert_eq!(
            item.observations,
            if item.session_id == "codex:shared" {
                2
            } else {
                1
            }
        );
        item.approved = true;
    }
    let search = || {
        run_search(
            &cfg,
            kb,
            &SearchOptions {
                query: "HeronQueue".into(),
                cwd: Some(CWD.into()),
                ..Default::default()
            },
        )
        .unwrap()
        .0
    };
    assert!(search().is_empty());
    assert!(!kb.join("_system/workspaces.json").exists());
    assert_eq!(bindings::apply_review(kb, review, true).unwrap().len(), 2);
    let mut hits = search();
    hits.sort_by(|a, b| a.agent.cmp(&b.agent));
    assert_eq!(hits.len(), 2);
    for (hit, agent) in hits.iter().zip(["codex", "gemini"]) {
        assert_eq!(hit.canonical_id, format!("{agent}:shared"));
        assert_eq!(hit.msgs, 2);
        assert_eq!(hit.cwd, CWD);
        assert_eq!(hit.original_cwd.as_deref(), Some(""));
        let timeline = engram::recall::show_session_configured(
            &cfg,
            kb,
            &hit.canonical_id,
            "timeline",
            None,
            500,
        )
        .unwrap()
        .unwrap();
        assert!(
            timeline.contains("prompt #0") && timeline.contains("assistant #0"),
            "{timeline}"
        );
        assert!(!timeline.contains("prompt #1"), "{timeline}");
    }
    assert!(bindings::review(kb, None).unwrap().sessions.is_empty());
    assert!(!engram::builder::has_unindexed_changes(&cfg, kb).unwrap());
}

#[test]
fn review_rejects_ambiguous_stale_or_incomplete_evidence_without_exposing_paths() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(root.path());
    let kb = Path::new(&cfg.kb_root);
    for (id, turns) in [
        ("legacy", vec![json!({"cwd":CWD})]),
        ("private", vec![json!({"cwd":"/work/hidden/project"})]),
        (
            "moved",
            vec![json!({"cwd":CWD}), json!({"cwd":"/work/old"})],
        ),
        (
            "unsafe",
            vec![
                json!({"cwd":"/untrusted/incomplete"}),
                json!({"cwd":"relative"}),
            ],
        ),
        ("missing", vec![]),
    ] {
        codex(root.path(), id, json!({"session_id":id}), &turns);
    }
    let swapped = codex(
        root.path(),
        "swapped",
        json!({"id":"swapped"}),
        &[json!({"cwd":CWD})],
    );
    let marker = gemini(root.path(), "relocated", CWD);
    let mixed = codex(
        root.path(),
        "mixed",
        json!({"id":"mixed"}),
        &[json!({"cwd":CWD})],
    );
    let mut lines = fs::read_to_string(&mixed).unwrap();
    lines.push_str(r#"{"type":"session_meta","payload":{"id":"other"}}"#);
    fs::write(&mixed, lines).unwrap();
    let malformed = codex(
        root.path(),
        "duplicate",
        json!({"id":"duplicate"}),
        &[json!({"cwd":CWD})],
    );
    let mut lines = fs::read_to_string(&malformed).unwrap();
    lines.push_str(
        r#"{"type":"turn_context","payload":{"cwd":"/untrusted/dup","cwd":"/work/heron"}}"#,
    );
    fs::write(&malformed, lines).unwrap();
    fs::remove_file(gemini(root.path(), "no-marker", CWD)).unwrap();
    run_build(&cfg, kb, &BuildOptions::default()).unwrap();
    privacy::edit(
        &cfg,
        kb,
        privacy::Selector::Project("/work/hidden".into()),
        false,
        true,
    )
    .unwrap();
    fs::write(marker, "/untrusted/another-root").unwrap();
    fs::write(swapped, "{}\n").unwrap();
    let review = bindings::review(kb, None).unwrap();
    let serialized = serde_json::to_string(&review).unwrap();
    assert!(!serialized.contains("/untrusted/") && !serialized.contains("/work/hidden"));
    for (id, status) in [
        ("codex:legacy", "candidate"),
        ("codex:private", "unavailable"),
        ("codex:moved", "conflict"),
        ("codex:unsafe", "unavailable"),
        ("codex:missing", "none"),
        ("codex:swapped", "unavailable"),
        ("codex:mixed", "unavailable"),
        ("codex:duplicate", "unavailable"),
        ("gemini:relocated", "unavailable"),
        ("gemini:no-marker", "none"),
    ] {
        let item = review.sessions.iter().find(|s| s.session_id == id).unwrap();
        assert_eq!(item.status, status, "{id}");
        assert_eq!(item.cwd.is_some(), status == "candidate");
    }
}

#[test]
fn owner_must_match_the_indexed_session_even_when_file_signature_matches() {
    let root = tempfile::tempdir().unwrap();
    codex(
        root.path(),
        "roll",
        json!({"id":"roll"}),
        &[json!({"cwd":CWD})],
    );
    let cfg = config(root.path());
    let kb = Path::new(&cfg.kb_root);
    run_build(&cfg, kb, &BuildOptions::default()).unwrap();
    assert_eq!(
        bindings::review(kb, None).unwrap().sessions[0].status,
        "candidate"
    );
    // Simulate a refreshed signature but a stale session-to-file association.
    let path = codex(
        root.path(),
        "roll",
        json!({"id":"other"}),
        &[json!({"cwd":CWD})],
    );
    let signature = adapters::dependency_signature(&path, "codex");
    let db = rusqlite::Connection::open(kb.join("_system/engram.db")).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE file_cache SET dep_sig=?1 WHERE agent='codex'",
            [signature]
        )
        .unwrap(),
        1
    );
    let review = bindings::review(kb, None).unwrap();
    let item = &review.sessions[0];
    assert_eq!(item.status, "unavailable");
    assert!(item.cwd.is_none());
}
