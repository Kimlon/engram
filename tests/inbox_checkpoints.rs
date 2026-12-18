//! Checkpoints record the selected window and track session revisions outside
//! it. Viewing a page or changing a personal mark must not advance the baseline.
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

const CWD: &str = "/work/fern";
const OTHER: &str = "/archive/fern";
const OPEN: &str = "FernDesk 自动启动尚未验证。";
const FAILED: &str = "FernDesk 断线重连验证失败。";
const SAVE: &[&str] = &["--checkpoint"];
const UNDO: &[&str] = &["--undo-checkpoint"];
const CHANGES: &[&str] = &["--since-last"];

struct Archive(TempDir);

impl Archive {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("sessions")).unwrap();
        let cfg = json!({"kb_root":root.join("kb"),"sources_only":true,
            "sources":[{"agent":"codex","root":root.join("sessions")}],
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
        fs::write(root.join("config.json"), cfg.to_string()).unwrap();
        Self(dir)
    }

    fn session(&self, id: &str, cwd: &str, offset: u64, prompt: &str, reply: &str) {
        let start = 1_796_083_200 + offset;
        let meta = json!({"type":"session_meta","timestamp":start,
            "payload":{"session_id":id,"cwd":cwd}});
        let user = json!({"type":"response_item","timestamp":start+1,
            "payload":{"type":"message","role":"user","content":prompt}});
        let answer = json!({"type":"response_item","timestamp":start+2,
            "payload":{"type":"message","role":"assistant","phase":"final_answer","content":reply}});
        fs::write(
            self.0.path().join(format!("sessions/rollout-{id}.jsonl")),
            format!("{meta}\n{user}\n{answer}\n"),
        )
        .unwrap();
    }

    fn checkpoints(&self) -> PathBuf {
        self.0.path().join("kb/_system/inbox-checkpoints.json")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.0.path())
            .env("HOME", self.0.path())
            .args(["--config", "config.json"])
            .args(args)
            .arg("--json")
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?} {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn inbox(&self, extra: &[&str]) -> Value {
        self.json(&[&["inbox", "--cwd", CWD][..], extra].concat())
    }
}

fn item<'a>(report: &'a Value, topic: &str) -> &'a Value {
    report["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            let index = row["evidence"][0].as_u64().unwrap() as usize;
            report["events"][index]["text"]
                .as_str()
                .unwrap()
                .contains(topic)
        })
        .unwrap_or_else(|| panic!("missing {topic} in {report}"))
}

#[test]
fn save_covers_unseen_pages_and_reading_never_creates_or_advances_it() {
    let a = Archive::new();
    let batch = (0..20)
        .map(|i| format!("FernDesk 组件{i}真机重启尚未验证。"))
        .collect::<String>();
    a.session(
        "batch",
        CWD,
        0,
        "核对。",
        &format!("{batch}FernDesk 模拟器验证通过。"),
    );
    a.json(&["build"]);
    let page = a.inbox(&["--since-last", "--max-tokens", "500"]);
    assert_eq!(page["coverage"]["has_checkpoint"], false);
    assert!(page["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item.get("change_reason").is_none()));
    assert_eq!(page["coverage"]["total_items"], 20);
    let cursor = page["next_cursor"].as_str().unwrap();
    assert!(!a.checkpoints().exists());
    let saved = a.inbox(SAVE);
    assert_eq!(saved["item_count"], 21);
    assert_eq!(saved["has_checkpoint"], true);
    assert!(saved["saved_at"].as_i64().unwrap() > 0);
    assert_eq!(saved["can_undo"], true);
    let bytes = fs::read(a.checkpoints()).unwrap();
    let delta = a.inbox(&["--view", "changes"]);
    assert_eq!(delta["coverage"]["has_checkpoint"], true);
    assert_eq!(delta["items"], json!([]));
    assert_eq!(delta["events"], json!([]));
    assert_eq!(a.inbox(&[])["coverage"]["total_items"], 20);
    assert!(!a
        .run(&["inbox", "--cwd", CWD, "--since-last", "--cursor", cursor])
        .status
        .success());
    assert_eq!(fs::read(a.checkpoints()).unwrap(), bytes);
    assert_eq!(a.inbox(UNDO)["has_checkpoint"], false);
    assert_eq!(a.inbox(CHANGES)["coverage"]["total_items"], 20);
}

#[test]
fn profiling_adds_only_read_timings_and_preserves_cursors_and_personal_state() {
    let a = Archive::new();
    a.session("first", CWD, 0, "核对。", OPEN);
    a.json(&["build"]);
    a.inbox(SAVE);
    let checkpoint = fs::read(a.checkpoints()).unwrap();
    let batch = (0..20)
        .map(|i| format!("FernDesk 组件{i}断线重连验证失败。"))
        .collect::<String>();
    a.session("batch", CWD, 10, "核对。", &batch);
    a.json(&["build"]);

    let page = |extra: &[&str]| {
        let args = [&["--since-last", "--max-tokens", "600"][..], extra].concat();
        let plain = a.inbox(&args);
        assert!(plain.get("timings_us").is_none());
        let mut measured = a.inbox(&[args.as_slice(), &["--profile"]].concat());
        let times = measured
            .as_object_mut()
            .unwrap()
            .remove("timings_us")
            .unwrap();
        for stage in [
            "discovery",
            "cache_read",
            "signatures",
            "checkpoint_read",
            "session_query",
            "read_evidence",
            "mark_lookup",
            "total",
        ] {
            assert!(times[stage].is_u64(), "{stage}: {times}");
        }
        assert_eq!(measured, plain);
        plain
    };
    let first = page(&[]);
    page(&["--cursor", first["next_cursor"].as_str().unwrap()]);
    let id = first["items"][0]["item_id"].as_str().unwrap();
    for action in [SAVE, UNDO, &["--check", id]] {
        let args = [&["inbox", "--cwd", CWD, "--profile"][..], action].concat();
        assert!(!a.run(&args).status.success());
    }
    assert_eq!(fs::read(a.checkpoints()).unwrap(), checkpoint);
    assert!(!a.0.path().join("kb/_system/inbox.json").exists());
}

#[test]
fn repeated_failure_and_user_correction_reopen_hidden_work_and_undo_replays_the_delta() {
    let a = Archive::new();
    a.session(
        "first",
        CWD,
        0,
        "核对。",
        &format!("{OPEN}{FAILED}FernDesk 离线模式尚未验证。FernDesk 主题色尚未验证。"),
    );
    a.json(&["build"]);
    let initial = a.inbox(&[]);
    for (topic, flag) in [
        ("自动启动", "--check"),
        ("断线重连", "--ignore"),
        ("主题色", "--ignore"),
    ] {
        a.inbox(&[flag, item(&initial, topic)["item_id"].as_str().unwrap()]);
    }
    assert_eq!(a.inbox(SAVE)["item_count"], 4);
    assert_eq!(a.inbox(CHANGES)["items"], json!([]));
    a.session(
        "retry",
        CWD,
        10,
        "改一下，FernDesk 自动启动改为默认关闭。",
        &format!("{FAILED}FernDesk 音频播放尚未验证。已修复 FernDesk 离线模式。"),
    );
    a.json(&["build"]);
    let delta = a.inbox(CHANGES);
    assert_eq!(delta["coverage"]["total_items"], 4, "{delta}");
    for (topic, reason) in [
        ("断线重连", "new_pending"),
        ("自动启动", "user_update"),
        ("音频播放", "new_item"),
        ("离线模式", "updated"),
    ] {
        assert_eq!(item(&delta, topic)["change_reason"], reason, "{delta}");
        let subset = a.inbox(&["--reason", reason]);
        assert_eq!(subset["coverage"]["total_items"], 1);
        assert_eq!(item(&subset, topic)["change_reason"], reason);
    }
    let rows = item(&delta, "断线重连")["evidence"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let quotes: Vec<_> = rows
        .iter()
        .map(|i| &delta["events"][i.as_u64().unwrap() as usize])
        .collect();
    assert!(quotes.iter().all(|e| e["text"] == FAILED));
    assert_ne!(quotes[0]["reference"], quotes[1]["reference"]);
    assert_eq!(quotes[0]["since_checkpoint"], false);
    assert_eq!(quotes[1]["since_checkpoint"], true);
    assert!(delta["events"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["since_checkpoint"].as_bool() == Some(e["session_id"] == "codex:retry")));
    assert_eq!(a.inbox(&["--view", "changes"])["items"], delta["items"]);
    assert_eq!(a.inbox(SAVE)["changed"], true);
    let repeated = a.inbox(SAVE);
    assert_eq!(repeated["changed"], false);
    assert_eq!(repeated["can_undo"], true);
    assert_eq!(a.inbox(CHANGES)["items"], json!([]));
    assert_eq!(a.inbox(UNDO)["can_undo"], false);
    let replay = a.inbox(CHANGES);
    assert_eq!(replay["items"], delta["items"]);
    assert_eq!(replay["events"], delta["events"]);
    assert!(!a
        .run(&["inbox", "--cwd", CWD, "--undo-checkpoint"])
        .status
        .success());
}

#[test]
fn scopes_are_independent_and_losing_old_evidence_does_not_create_an_update() {
    let a = Archive::new();
    a.session("old", CWD, 0, "核对。", OPEN);
    a.session("recent", CWD, 10, "核对。", OPEN);
    a.session("sibling", OTHER, 20, "核对。", OPEN);
    a.json(&["build"]);
    a.inbox(&["--limit", "2", "--checkpoint"]);
    for flags in [
        &["--since-last"][..],
        &["--since-last", "--deep"],
        &["--since-last", "--limit", "2", "--agent", "codex"],
        &["--since-last", "--limit", "2", "--since", "2026-01-01"],
    ] {
        assert_eq!(
            a.inbox(flags)["coverage"]["has_checkpoint"],
            false,
            "{flags:?}"
        );
    }
    let sibling = a.json(&["inbox", "--cwd", OTHER, "--limit", "2", "--since-last"]);
    assert_eq!(sibling["coverage"]["has_checkpoint"], false);
    a.json(&["inbox", "--cwd", OTHER, "--limit", "2", "--checkpoint"]);
    a.session("new", CWD, 30, "核对。", "FernDesk 文件导入尚未验证。");
    a.json(&["build"]);
    let changes = a.inbox(&["--since-last", "--deep", "--limit", "2"]);
    assert_eq!(changes["coverage"]["has_checkpoint"], true);
    assert_eq!(changes["coverage"]["total_items"], 1, "{changes}");
    assert_eq!(item(&changes, "文件导入")["change_reason"], "new_item");
    a.inbox(&["--undo-checkpoint", "--limit", "2"]);
    assert_eq!(
        a.json(&["inbox", "--cwd", OTHER, "--limit", "2", "--since-last"])["items"],
        json!([])
    );
}

#[test]
fn empty_window_tracks_new_sessions_beyond_it_and_undo_restores_the_gap() {
    let a = Archive::new();
    let changes = || a.inbox(&["--limit", "2", "--since-last"]);
    let save = || a.inbox(&["--limit", "2", "--checkpoint"]);
    for i in 0..3 {
        a.session(
            &format!("initial-{i}"),
            CWD,
            i * 10,
            "核对。",
            "可选多种颜色。",
        );
    }
    a.json(&["build"]);
    assert_eq!(save()["item_count"], 0);
    let before = changes();
    assert_eq!(before["coverage"]["more_sessions"], true);
    assert_eq!(before["coverage"]["checkpoint_gap"], false);
    assert_eq!(before["coverage"]["pending_sessions"], 0);

    a.session("missed", CWD, 30, "核对。", OPEN);
    a.session("sibling", OTHER, 35, "核对。", FAILED);
    for i in 0..3 {
        a.session(
            &format!("after-{i}"),
            CWD,
            40 + i * 10,
            "核对。",
            "可选多种颜色。",
        );
    }
    a.json(&["build"]);
    let after = changes();
    assert_eq!(after["items"], json!([]));
    assert_eq!(after["coverage"]["scanned_sessions"], 2);
    assert_eq!(after["coverage"]["checkpoint_gap"], true);
    // Count the missed task's session and one newer session without tasks.
    assert_eq!(after["coverage"]["pending_sessions"], 2);
    let caught = a.inbox(&["--limit", "2", "--catch-up"]);
    assert_eq!(caught["coverage"]["extra_sessions"], 2);
    assert_eq!(caught["coverage"]["total_items"], 1);
    assert_eq!(caught["events"][0]["session_id"], "codex:missed");
    assert_eq!(save()["changed"], true);
    assert_eq!(changes()["coverage"]["pending_sessions"], 0);
    assert_eq!(save()["changed"], false);
    a.inbox(&["--limit", "2", "--undo-checkpoint"]);
    assert_eq!(changes()["coverage"], after["coverage"]);
}

#[test]
fn rewriting_an_older_session_without_moving_its_timestamp_creates_a_gap() {
    let a = Archive::new();
    a.session("early", CWD, 0, "核对。", "可选多种颜色。");
    a.session("late", CWD, 10, "核对。", OPEN);
    a.json(&["build"]);
    a.inbox(&["--limit", "1", "--checkpoint"]);
    a.session("early", CWD, 0, "核对。", FAILED);
    a.json(&["build"]);
    let changes = a.inbox(&["--limit", "1", "--view", "changes"]);
    assert_eq!(changes["items"], json!([]));
    assert_eq!(changes["coverage"]["checkpoint_gap"], true);
    assert_eq!(changes["coverage"]["pending_sessions"], 1);
    let caught = a.inbox(&["--limit", "1", "--view", "changes", "--catch-up"]);
    assert_eq!(caught["coverage"]["extra_sessions"], 1);
    assert_eq!(caught["coverage"]["total_items"], 1);
    assert_eq!(caught["events"][0]["text"], FAILED);
    assert_eq!(caught["events"][0]["session_id"], "codex:early");
}

#[test]
fn legacy_checkpoint_preserves_seen_items_and_reports_unknown_older_coverage() {
    let a = Archive::new();
    a.session("early", CWD, 0, "核对。", FAILED);
    a.session("late", CWD, 10, "核对。", OPEN);
    a.json(&["build"]);
    let catch_up = || a.run(&["inbox", "--cwd", CWD, "--limit", "1", "--catch-up"]);
    assert!(!catch_up().status.success());
    assert!(!a.checkpoints().exists());
    a.inbox(&["--limit", "1", "--checkpoint"]);
    let path = a.checkpoints();
    let saved = fs::read(&path).unwrap();
    assert!(!a
        .run(&["inbox", "--cwd", CWD, "--catch-up"])
        .status
        .success());
    assert_eq!(fs::read(&path).unwrap(), saved);
    let mut data: Value = serde_json::from_slice(&saved).unwrap();
    let current = data["entries"][0]["current"].as_object_mut().unwrap();
    let sessions = current.remove("sessions").unwrap();
    assert_eq!(sessions.as_array().unwrap().len(), 2);
    let legacy = serde_json::to_vec(&data).unwrap();
    fs::write(&path, &legacy).unwrap();
    let report = a.inbox(&["--limit", "1", "--since-last"]);
    assert_eq!(report["items"], json!([]));
    assert_eq!(report["coverage"]["has_checkpoint"], true);
    assert_eq!(report["coverage"]["checkpoint_gap"], true);
    assert!(report["coverage"].get("pending_sessions").is_none());
    assert!(!catch_up().status.success());
    assert_eq!(fs::read(path).unwrap(), legacy);
}

#[test]
fn catch_up_merges_failures_and_resolves_later_checks_before_filtering() {
    let a = Archive::new();
    let catch_up = |extra: &[&str]| a.inbox(&[&["--limit", "2", "--catch-up"][..], extra].concat());
    a.session("unrelated", CWD, 0, "核对。", "FernDesk 历史备份尚未验证。");
    a.session("settings", CWD, 10, "核对。", OPEN);
    a.session("first", CWD, 20, "核对。", FAILED);
    a.json(&["build"]);
    let tasks = a.inbox(&["--limit", "2"]);
    let id = item(&tasks, "断线重连")["item_id"].as_str().unwrap();
    a.inbox(&["--limit", "2", "--ignore", id]);
    a.inbox(&["--limit", "2", "--checkpoint"]);
    let saved = fs::read(a.checkpoints()).unwrap();

    a.session("second", CWD, 30, "核对。", FAILED);
    a.session(
        "correction",
        CWD,
        40,
        "改一下，FernDesk 自动启动改为默认关闭。",
        "可选多种颜色。",
    );
    a.session("third", CWD, 50, "核对。", FAILED);
    a.session("export", CWD, 60, "核对。", "FernDesk 日志导出尚未验证。");
    a.session(
        "sibling",
        OTHER,
        65,
        "核对。",
        "FernDesk 断线重连验证通过。",
    );
    a.session("verified", CWD, 70, "核对。", "FernDesk 日志导出验证通过。");
    a.session("new", CWD, 80, "核对。", "FernDesk 音频播放尚未验证。");
    a.json(&["build"]);
    let recent = a.inbox(&["--limit", "2", "--reason", "new_item"]);
    assert_eq!(recent["coverage"]["pending_sessions"], 4);
    assert_eq!(recent["coverage"]["total_items"], 1);
    assert_eq!(recent["events"][0]["session_id"], "codex:new");

    let delta = catch_up(&["--since-last"]);
    assert_eq!(delta["coverage"]["catch_up"], true);
    assert_eq!(delta["coverage"]["extra_sessions"], 4);
    assert_eq!(delta["coverage"]["pending_sessions"], 0);
    assert_eq!(delta["coverage"]["checkpoint_gap"], false);
    assert_eq!(delta["coverage"]["total_items"], 3, "{delta}");
    assert_eq!(delta["coverage"]["remaining_items"], 0);
    // A small read batch must not force one page per item. Both older
    // priority changes precede the most recent new task.
    assert_eq!(delta["items"][2]["change_reason"], "new_item");
    assert_eq!(item(&delta, "断线重连")["change_reason"], "new_pending");
    assert_eq!(item(&delta, "自动启动")["change_reason"], "user_update");
    let failed = catch_up(&["--state", "pending", "--reason", "new_pending"]);
    assert_eq!(failed["coverage"]["total_items"], 1);
    assert_eq!(failed["items"][0]["evidence"], json!([0, 1, 2]));
    for (i, name) in ["first", "second", "third"].into_iter().enumerate() {
        let event = &failed["events"][i];
        assert_eq!(event["session_id"], format!("codex:{name}"));
        assert_eq!(event["since_checkpoint"], i != 0);
    }
    let closed = catch_up(&["--state", "verified"]);
    assert_eq!(closed["coverage"]["total_items"], 1);
    assert_eq!(item(&closed, "日志导出")["evidence"], json!([0, 1]));
    assert_eq!(closed["events"][0]["session_id"], "codex:export");
    assert_eq!(closed["events"][1]["session_id"], "codex:verified");
    assert_eq!(fs::read(a.checkpoints()).unwrap(), saved);
    a.inbox(&["--limit", "2", "--checkpoint"]);
    assert_eq!(catch_up(&[])["items"], json!([]));
    a.inbox(&["--limit", "2", "--undo-checkpoint"]);
    let replay = catch_up(&[]);
    assert_eq!(replay["items"], delta["items"]);
    assert_eq!(replay["events"], delta["events"]);
}

#[test]
fn catch_up_pages_count_remaining_items_after_each_page_without_repeats() {
    let a = Archive::new();
    a.session("initial", CWD, 0, "核对。", OPEN);
    a.json(&["build"]);
    a.inbox(&["--limit", "2", "--checkpoint"]);
    for i in 1..=12 {
        a.session(
            &format!("task-{i}"),
            CWD,
            i * 10,
            "核对。",
            &format!("FernDesk 组件{i}真机重启尚未验证。"),
        );
    }
    a.json(&["build"]);
    let args = [
        "--limit",
        "2",
        "--catch-up",
        "--reason",
        "new_item",
        "--max-tokens",
        "700",
    ];
    let mut page = a.inbox(&args);
    assert!(page["next_cursor"].is_string(), "{page}");
    let mut seen = std::collections::HashSet::new();
    loop {
        assert_eq!(page["coverage"]["total_items"], 12);
        assert_eq!(page["coverage"]["extra_sessions"], 10);
        let items = page["items"].as_array().unwrap();
        assert!(!items.is_empty());
        for row in items {
            assert!(seen.insert(row["item_id"].as_str().unwrap().to_owned()));
        }
        assert_eq!(page["coverage"]["remaining_items"], 12 - seen.len());
        let Some(cursor) = page["next_cursor"].as_str() else {
            break;
        };
        page = a.inbox(&[args.as_slice(), &["--cursor", cursor]].concat());
    }
    assert_eq!(seen.len(), 12);
}

#[test]
fn unchanged_session_entering_the_window_is_not_a_new_item() {
    let a = Archive::new();
    a.session("old", CWD, 0, "核对。", OPEN);
    a.session("top", CWD, 10, "核对。", "可选多种颜色。");
    a.json(&["build"]);
    a.inbox(&["--limit", "1", "--checkpoint"]);
    fs::remove_file(a.0.path().join("sessions/rollout-top.jsonl")).unwrap();
    a.json(&["build"]);
    assert_eq!(a.inbox(&["--limit", "1"])["coverage"]["total_items"], 1);
    for flag in ["--since-last", "--catch-up"] {
        assert_eq!(a.inbox(&["--limit", "1", flag])["items"], json!([]));
    }
}

#[test]
fn catch_up_on_an_appended_older_session_only_marks_new_turns_as_fresh() {
    use std::io::Write;

    let a = Archive::new();
    a.session("old", CWD, 0, "核对。", OPEN);
    a.session("top", CWD, 10, "核对。", "可选多种颜色。");
    a.json(&["build"]);
    a.inbox(&["--limit", "1", "--checkpoint"]);

    let append = |offset: u64, reply: &str| {
        let event = json!({"type":"response_item","timestamp":1_796_083_200 + offset,
            "payload":{"type":"message","role":"assistant","phase":"final_answer","content":reply}});
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(a.0.path().join("sessions/rollout-old.jsonl"))
            .unwrap();
        writeln!(file, "{event}").unwrap();
        drop(file);
        a.json(&["build"]);
        let report = a.inbox(&["--limit", "1", "--catch-up"]);
        assert_eq!(report["coverage"]["extra_sessions"], 1);
        report
    };
    let neutral = append(3, "还有两种配色。");
    assert_eq!(neutral["items"], json!([]));
    assert_eq!(neutral["events"], json!([]));

    let first = append(4, FAILED);
    assert_eq!(first["coverage"]["total_items"], 1);
    assert_eq!(first["events"].as_array().unwrap().len(), 1);
    assert_eq!(first["events"][0]["text"], FAILED);
    assert_eq!(first["events"][0]["since_checkpoint"], true);

    let repeated = append(5, FAILED);
    assert_eq!(repeated["coverage"]["total_items"], 1);
    assert_eq!(item(&repeated, "断线重连")["evidence"], json!([0, 1]));
    let events = &repeated["events"];
    assert_ne!(events[0]["reference"], events[1]["reference"]);
    assert_eq!(events[0]["since_checkpoint"], true);
    assert_eq!(events[1]["since_checkpoint"], true);

    let reopened = append(6, OPEN);
    assert_eq!(reopened["coverage"]["total_items"], 2);
    assert_eq!(item(&reopened, "自动启动")["change_reason"], "new_pending");
    let rows = item(&reopened, "自动启动")["evidence"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (i, row) in rows.iter().enumerate() {
        let event = &reopened["events"][row.as_u64().unwrap() as usize];
        assert_eq!(event["text"], OPEN);
        assert_eq!(event["since_checkpoint"], i == 1);
    }
}

#[test]
fn catch_up_mark_resolves_old_evidence_across_batches_without_advancing_the_baseline() {
    let a = Archive::new();
    a.session("initial", CWD, 0, "核对。", "可选多种颜色。");
    a.json(&["build"]);
    a.inbox(&["--limit", "1", "--checkpoint"]);
    let saved = fs::read(a.checkpoints()).unwrap();
    a.session("missed", CWD, 10, "核对。", &format!("{OPEN}{FAILED}"));
    a.session("new", CWD, 20, "核对。", "可选多种颜色。");
    a.json(&["build"]);
    let read = || a.inbox(&["--limit", "1", "--catch-up"]);
    let delta = read();
    assert_eq!(delta["items"].as_array().unwrap().len(), 2);
    let id = item(&delta, "自动启动")["item_id"].as_str().unwrap();
    assert!(!a
        .run(&["inbox", "--cwd", CWD, "--limit", "1", "--check", id])
        .status
        .success());
    a.inbox(&["--limit", "1", "--catch-up", "--check", id]);
    assert_eq!(read()["coverage"]["total_items"], 1);
    a.inbox(&["--limit", "1", "--catch-up", "--undo", id]);
    assert_eq!(read()["items"], delta["items"]);
    assert_eq!(fs::read(a.checkpoints()).unwrap(), saved);
}

#[test]
fn saving_a_due_reminder_suppresses_only_the_delta_and_preserves_the_mark() {
    let a = Archive::new();
    a.session("later", CWD, 0, "核对。", OPEN);
    a.json(&["build"]);
    let first = a.inbox(&[]);
    let key = first["items"][0]["item_id"].as_str().unwrap();
    a.inbox(&["--later", key, "--until", "7d"]);
    a.inbox(SAVE);
    let mark = a.inbox(&["--later", key, "--until", "1s"]);
    let deadline = mark["personal"]["until"].as_u64().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(deadline <= now + 1);
    std::thread::sleep(Duration::from_secs(deadline.saturating_sub(now)));
    assert_eq!(item(&a.inbox(CHANGES), "自动启动")["change_reason"], "due");
    let due = a.inbox(&["--reason", "due", "--catch-up"]);
    assert_eq!(item(&due, "自动启动")["change_reason"], "due");
    assert_eq!(due["events"][0]["since_checkpoint"], false);
    a.inbox(SAVE);
    assert_eq!(a.inbox(CHANGES)["items"], json!([]));
    let review = a.inbox(&["--view", "review"]);
    assert_eq!(review["items"][0]["personal"], mark["personal"]);
    assert_eq!(review["items"][0]["review_reason"], "due");
}

#[test]
fn checkpoints_survive_rebuild_without_private_text_and_corruption_blocks_writes() {
    let a = Archive::new();
    a.session("private-id", CWD, 0, "核对。", OPEN);
    a.json(&["build"]);
    let first = a.inbox(&[]);
    let at = first["events"][0]["reference"].as_str().unwrap();
    a.inbox(SAVE);
    let path = a.checkpoints();
    let data = fs::read_to_string(&path).unwrap();
    for private in [CWD, "private-id", "FernDesk", "自动启动", at] {
        assert!(!data.contains(private));
    }
    a.json(&["build", "--force"]);
    assert_eq!(fs::read_to_string(&path).unwrap(), data);
    assert_eq!(a.inbox(CHANGES)["items"], json!([]));
    let mut invalid: Value = serde_json::from_str(&data).unwrap();
    invalid["entries"][0]["current"]["sessions"][0] = json!("invalid");
    let invalid = serde_json::to_vec(&invalid).unwrap();
    for broken in [&data.as_bytes()[..data.len() / 2], &invalid] {
        fs::write(&path, broken).unwrap();
        for flag in ["--since-last", "--checkpoint", "--undo-checkpoint"] {
            assert!(!a.run(&["inbox", "--cwd", CWD, flag]).status.success());
            assert_eq!(fs::read(&path).unwrap(), broken);
        }
        let lint = engram::builder::run_lint(&a.0.path().join("kb")).unwrap();
        assert!(lint.structural_errors > 0);
        assert!(lint
            .issues
            .iter()
            .any(|issue| issue.file == "_system/inbox-checkpoints.json"));
    }
}

#[test]
fn statement_positions_are_optional_private_and_bound_to_the_source() {
    let a = Archive::new();
    a.session("entry", CWD, 10, "请核对。", &format!("{OPEN}{FAILED}"));
    a.json(&["build"]);
    let path = a.0.path().join("kb/_system/engram.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    let read = || {
        db.query_row("SELECT spans FROM inbox_spans", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
    };
    let spans = read();
    assert!(spans.contains("pending"));
    for s in [CWD, "FernDesk", "核对", "自动启动"] {
        assert!(!spans.contains(s));
    }
    let expected = a.inbox(&[]);
    assert_eq!(expected["coverage"]["total_items"], 2);
    // Even a valid JSON replacement with a different number of spans is stale.
    db.execute("UPDATE inbox_spans SET spans='[[],[]]'", [])
        .unwrap();
    assert_eq!(a.inbox(&[]), expected);
    assert_eq!(read(), "[[],[]]");
    db.execute("DROP TABLE inbox_spans", []).unwrap();
    assert_eq!(a.inbox(&[]), expected);
    db.execute("DELETE FROM meta WHERE key='inbox_spans_version'", [])
        .unwrap();
    assert_eq!(a.inbox(&[]), expected);
    let refreshed = a.json(&["build"]);
    assert_eq!(refreshed["sessions_upserted"], 0);
    assert_eq!(read(), spans);
    assert_eq!(a.inbox(&[])["events"], expected["events"]);

    // Older writers do not know the derived table. Never apply old
    // classifications to a replacement of equal byte length.
    db.execute(
        "UPDATE source_records SET asst_json=replace(asst_json,'验证失败','验证通过')",
        [],
    )
    .unwrap();
    let changed = a.inbox(&["--view", "all"]);
    assert_eq!(item(&changed, "断线重连")["status"], "verified");
    assert_eq!(read(), spans);
}

#[test]
fn incremental_changes_replace_only_affected_statement_positions_and_remove_orphans() {
    let a = Archive::new();
    a.session("one", CWD, 0, "核对。", OPEN);
    a.session("two", CWD, 10, "核对。", FAILED);
    a.json(&["build"]);
    let path = a.0.path().join("kb/_system/engram.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER preserve_unmodified BEFORE INSERT ON inbox_spans
        WHEN NEW.canonical_id='codex:one' BEGIN SELECT RAISE(ABORT,'unexpected reindex'); END;",
    )
    .unwrap();
    a.session("two", CWD, 10, "核对。", "FernDesk 断线重连测试通过。");
    a.json(&["build"]);
    let count = |kind: &str| {
        db.query_row(
            "SELECT count(*) FROM inbox_spans WHERE instr(spans, ?1)>0",
            [kind],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(count("verification"), 1);
    assert_eq!(count("pending"), 1);
    fs::remove_file(a.0.path().join("sessions/rollout-two.jsonl")).unwrap();
    a.json(&["build"]);
    assert_eq!(count("verification"), 0);
    assert_eq!(count("pending"), 1);
}
