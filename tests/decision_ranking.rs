use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::process::Command;
use tempfile::TempDir;

const CWD: &str = "/work/cedar";
const TOPIC: &str = "CedarLaunch";
const START: u64 = 1_796_083_200;

fn cli(dir: &TempDir, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_engram"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .args(["--config", "config.json"])
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?} {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn decision_evidence_outside_the_first_search_page_survives_scoped_selection() {
    let dir = TempDir::new().unwrap();
    let codex = dir.path().join("codex");
    let claude = dir.path().join("claude");
    fs::create_dir(&codex).unwrap();
    fs::create_dir(&claude).unwrap();
    let cfg = json!({"kb_root":dir.path().join("kb"),"sources_only":true,
        "sources":[{"agent":"codex","root":codex},{"agent":"claude","root":claude}],
        "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
    fs::write(dir.path().join("config.json"), cfg.to_string()).unwrap();

    let session = |id: &str, cwd: &str, start: u64, prompt: &str, reply: &str| {
        let meta = json!({"type":"session_meta","timestamp":start,
            "payload":{"session_id":id,"cwd":cwd}});
        let user = json!({"type":"response_item","timestamp":start+1,
            "payload":{"type":"message","role":"user","content":prompt}});
        let answer = json!({"type":"response_item","timestamp":start+2,
            "payload":{"type":"message","role":"assistant","phase":"final_answer","content":reply}});
        fs::write(
            codex.join(format!("rollout-{id}.jsonl")),
            format!("{meta}\n{user}\n{answer}\n"),
        )
        .unwrap();
    };
    // Titles and repeated terms should still rank well for ordinary search.
    for i in 0..7 {
        session(
            &format!("guide-{i}"),
            CWD,
            START + 100 + i,
            &format!("CedarLaunch 指南第{i}页。CedarLaunch 怎么用？"),
            "CedarLaunch 是启动开关。CedarLaunch 位于设置页。",
        );
    }
    session(
        "revision",
        CWD,
        START,
        "请更正启动配置，把 CedarLaunch 改为默认关闭。",
        "收到。",
    );
    session(
        "pending",
        CWD,
        START + 10,
        "检查设备上的启动行为。",
        "CedarLaunch 真机重启尚未验证。",
    );
    session(
        "patch",
        CWD,
        START + 20,
        "处理启动配置。",
        "已实现 CedarLaunch 的新默认值。",
    );

    // Each excluded session also has a strong reason to be promoted.
    session(
        "outside",
        "/work/cedar-next",
        START + 200,
        "改一下，CedarLaunch 默认开启。",
        "收到。",
    );
    session(
        "stale",
        CWD,
        1_704_067_200,
        "改一下，CedarLaunch 默认开启。",
        "收到。",
    );
    let other = json!({"type":"user","cwd":CWD,"timestamp":START+300,
        "message":{"content":"改一下，CedarLaunch 默认开启。"}});
    fs::write(claude.join("other.jsonl"), other.to_string()).unwrap();
    assert_eq!(cli(&dir, &["build"])["sessions_total"], 13);

    let filtered = |cmd, extra: &[&str]| {
        let mut args = vec![
            cmd,
            TOPIC,
            "--cwd",
            CWD,
            "--agent",
            "codex",
            "--since",
            "2026-01-01",
        ];
        args.extend_from_slice(extra);
        cli(&dir, &args)
    };
    let search = filtered("search", &["--limit", "12"]);
    let ids: Vec<_> = search["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["canonical_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 10);
    assert!(
        ids[..6].iter().all(|id| id.starts_with("codex:guide-")),
        "{ids:?}"
    );

    let report = filtered("decisions", &[]);
    let events = report["events"].as_array().unwrap();
    let selected: HashSet<_> = events
        .iter()
        .map(|e| e["session_id"].as_str().unwrap())
        .collect();
    assert!(
        selected.len() <= 6 && selected.iter().all(|id| ids.contains(id)),
        "{selected:?}"
    );
    for (session, kind, quote) in [
        ("codex:revision", "user_update", "默认关闭"),
        ("codex:pending", "pending", "尚未验证"),
        ("codex:patch", "implementation", "已实现"),
    ] {
        assert!(ids[6..].contains(&session), "{ids:?}");
        assert!(
            events.iter().any(|e| e["session_id"] == session
                && e["kind"] == kind
                && e["text"].as_str().unwrap().contains(quote)),
            "{session} missing from {selected:?}"
        );
    }
    assert_eq!(
        filtered("search", &[])["hits"],
        json!(search["hits"].as_array().unwrap()[..6])
    );
}

#[test]
fn short_verification_in_a_middle_chunk_survives_stronger_mentions() {
    const QUERY: &str = "BrookRelay";
    const CHECK: &str = "BrookRelay 桌面断线重连测试通过。";
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    let kb = dir.path().join("kb");
    fs::create_dir(&src).unwrap();
    let cfg = json!({"kb_root":kb,"sources_only":true,
        "sources":[{"agent":"codex","root":src}],
        "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
    fs::write(dir.path().join("config.json"), cfg.to_string()).unwrap();

    let session = |id: &str, cwd: &str, start: u64, prompt: &str, replies: &[&str]| {
        let meta = json!({"type":"session_meta","timestamp":start,
            "payload":{"session_id":id,"cwd":cwd}});
        let user = json!({"type":"response_item","timestamp":start+1,
            "payload":{"type":"message","role":"user","content":prompt}});
        let mut lines = format!("{meta}\n{user}\n");
        for (index, reply) in replies.iter().enumerate() {
            let answer = json!({"type":"response_item","timestamp":start+2+index as u64,
                "payload":{"type":"message","role":"assistant","phase":"final_answer","content":reply}});
            lines.push_str(&format!("{answer}\n"));
        }
        fs::write(src.join(format!("rollout-{id}.jsonl")), lines).unwrap();
    };
    for i in 0..8 {
        session(
            &format!("guide-{i}"),
            CWD,
            START + 100 + i,
            "BrookRelay 的入口在哪？BrookRelay 怎么用？",
            &["BrookRelay 的入口在侧栏。"],
        );
    }

    // Place the only matching turn outside both 12k assistant windows and
    // keep it out of the stored conclusions and recent assistant replies.
    let padding = "background notes ".repeat(800);
    let later = (0..16)
        .map(|i| format!("最终决定，ArchiveSort 第{i}页采用分段缓存。"))
        .collect::<Vec<_>>();
    let mut replies = vec![padding.as_str(), CHECK, padding.as_str()];
    replies.extend(later.iter().map(String::as_str));
    session("checked", CWD, START, "请核对连接行为。", &replies);
    replies[1] = "BrookRelay 测试通过。";
    session(
        "outside",
        "/work/cedar-next",
        START + 300,
        "检查设置。",
        &replies,
    );
    assert_eq!(cli(&dir, &["build"])["sessions_total"], 10);

    let db = engram::db::Database::open_readonly(&kb).unwrap();
    let target = db
        .get_session_by_id_or_prefix("codex:checked")
        .unwrap()
        .unwrap();
    assert!(!target.conclusions.iter().any(|c| c.text.contains(QUERY)));
    assert!(!target.asst_tail.iter().any(|s| s.contains(QUERY)));
    let matches: i64 = db.conn.query_row(
        "SELECT count(*) FROM sessions_fts JOIN session_chunks c ON c.chunk_id = -sessions_fts.rowid
         WHERE sessions_fts MATCH ?1 AND c.doc_id = ?2 AND c.msg_idx = 1",
        rusqlite::params![QUERY, target.doc_id],
        |r| r.get(0),
    ).unwrap();
    assert_eq!(matches, 1);
    let search = cli(&dir, &["search", QUERY, "--cwd", CWD, "--limit", "24"]);
    let hits = search["hits"].as_array().unwrap();
    let rank = hits
        .iter()
        .position(|h| h["canonical_id"] == "codex:checked")
        .unwrap();
    assert!(rank >= 7, "ordinary search rank {}", rank + 1);

    let report = cli(&dir, &["decisions", QUERY, "--cwd", CWD]);
    let events = report["events"].as_array().unwrap();
    let selected = events
        .iter()
        .map(|e| e["session_id"].as_str().unwrap())
        .collect::<HashSet<_>>();
    assert!(selected.len() <= 6 && events.iter().all(|e| e["cwd"] == CWD));
    let check = events
        .iter()
        .find(|e| e["kind"] == "verification" && e["session_id"] == "codex:checked")
        .unwrap_or_else(|| panic!("middle check missing from {selected:?}"));
    assert_eq!(check["text"], CHECK);
    assert_eq!(check["origin"]["index"], 1);
    let at = check["reference"].as_str().unwrap().parse().unwrap();
    let opened = engram::recall::show_at(&kb, "codex:checked", &at, 500)
        .unwrap()
        .unwrap();
    assert!(opened.contains("已校验") && opened.contains(CHECK));
}
