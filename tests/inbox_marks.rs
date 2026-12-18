use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

const CWD: &str = "/work/cedar";
const OTHER: &str = "/archive/cedar";
const OPEN: &str = "CedarLaunch 自动启动尚未验证。";
const MARKED: &[&str] = &["--view", "marked"];
const REVIEW: &[&str] = &["--view", "review"];

struct Archive(TempDir);

impl Archive {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("sessions");
        fs::create_dir(&src).unwrap();
        let cfg = json!({"kb_root":dir.path().join("kb"),"sources_only":true,
            "sources":[{"agent":"codex","root":src}],
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
        fs::write(dir.path().join("config.json"), cfg.to_string()).unwrap();
        Self(dir)
    }

    fn single() -> Self {
        let a = Self::new();
        a.session("original", CWD, 0, "核对启动配置。", OPEN);
        a.cli(&["build", "--json"]);
        a
    }

    fn session(&self, id: &str, cwd: &str, offset: u64, prompt: &str, reply: &str) {
        let start = 1_796_083_200 + offset;
        let meta =
            json!({"type":"session_meta","timestamp":start,"payload":{"session_id":id,"cwd":cwd}});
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

    fn marks(&self) -> PathBuf {
        self.0.path().join("kb/_system/inbox.json")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.0.path())
            .env("HOME", self.0.path())
            .args(["--config", "config.json"])
            .args(args)
            .output()
            .unwrap()
    }

    fn cli(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn inbox(&self, extra: &[&str]) -> Value {
        let mut args = vec!["inbox", "--cwd", CWD, "--json"];
        args.extend_from_slice(extra);
        serde_json::from_str(&self.cli(&args)).unwrap()
    }

    fn reject(&self, extra: &[&str]) {
        let mut args = vec!["inbox", "--cwd", CWD, "--json"];
        args.extend_from_slice(extra);
        let out = self.run(&args);
        assert!(!out.status.success(), "{args:?} {out:?}");
    }
}

fn items(report: &Value) -> &[Value] {
    report["items"].as_array().unwrap()
}

fn only(report: &Value) -> &Value {
    assert_eq!(items(report).len(), 1, "{report}");
    &items(report)[0]
}

fn id(item: &Value) -> &str {
    let id = item["item_id"].as_str().unwrap();
    assert!(!id.is_empty());
    id
}

fn first_event<'a>(report: &'a Value, item: &Value) -> &'a Value {
    let index = item["evidence"][0].as_u64().unwrap() as usize;
    &report["events"][index]
}

#[test]
fn checking_one_version_and_device_preserves_other_projects_and_source_references() {
    let a = Archive::new();
    let subject = "CedarLaunch v1 真机重启尚未验证。";
    a.session("private-original", CWD, 0, "盘点启动配置。",
        &format!("{subject}CedarLaunch v1 模拟器重启尚未验证。CedarLaunch v2 真机重启尚未验证。CedarLaunch 冷启动验证通过。最终决定，CedarLaunch 重试采用串行队列。"));
    a.session("private-copy", OTHER, 10, "盘点启动配置。", subject);
    a.cli(&["build", "--json"]);
    let active = a.inbox(&[]);
    assert_eq!(items(&active).len(), 3, "{active}");
    let target = items(&active)
        .iter()
        .find(|i| first_event(&active, i)["text"] == subject)
        .unwrap();
    let original = first_event(&active, target);
    let key = id(target);
    assert!(target["personal"].is_null());
    assert_eq!(target["can_undo"], false);
    let write = a.inbox(&["--check", key]);
    assert_eq!(write["personal"]["state"], "checked");
    assert_eq!(write["hidden"], true);
    assert_eq!(write["needs_review"], false);
    assert_eq!(write["can_undo"], true);
    assert!(write.get("status").is_none() && write.get("evidence").is_none());

    a.cli(&["build", "--force", "--json"]);
    let remaining = a.inbox(&["--view", "active"]);
    assert_eq!(items(&remaining).len(), 2);
    assert!(
        remaining.to_string().contains("v1 模拟器") && remaining.to_string().contains("v2 真机")
    );
    assert_eq!(items(&a.inbox(&["--view", "all"])).len(), 5);
    assert_eq!(
        items(&a.inbox(&["--view", "all", "--state", "pending"])).len(),
        3
    );
    let marked = a.inbox(MARKED);
    let item = only(&marked);
    assert_eq!(item["status"], "pending");
    assert_eq!(item["personal"], write["personal"]);
    assert_eq!(first_event(&marked, item), original);
    let at = original["reference"].as_str().unwrap();
    let opened = a.cli(&["show", "codex:private-original", "--at", at]);
    assert!(
        opened.contains("已校验") && opened.contains(subject),
        "{opened}"
    );

    let other: Value = serde_json::from_str(&a.cli(&["inbox", "--cwd", OTHER, "--json"])).unwrap();
    assert_ne!(id(only(&other)), key);
    assert!(only(&other)["personal"].is_null());
    assert!(!a
        .run(&["inbox", "--cwd", OTHER, "--ignore", key])
        .status
        .success());
    let file: Value = serde_json::from_slice(&fs::read(a.marks()).unwrap()).unwrap();
    let raw = file.to_string().to_lowercase();
    for secret in [
        CWD,
        OTHER,
        "private-original",
        "codex:",
        "cedarlaunch",
        "真机重启",
        "盘点启动",
        at,
    ] {
        assert!(!raw.contains(secret), "{secret} in personal metadata");
    }
}

#[test]
fn duplicate_marks_preserve_single_step_undo_and_clear_is_reversible() {
    let a = Archive::single();
    let initial = a.inbox(&[]);
    let key = id(only(&initial));
    a.inbox(&["--ignore", key]);
    a.inbox(&["--check", key]);
    let repeated = a.inbox(&["--check", key]);
    assert_eq!(repeated["can_undo"], true);
    let restored = a.inbox(&["--undo", key]);
    assert_eq!(restored["personal"]["state"], "ignored");
    assert_eq!(restored["can_undo"], false);
    a.reject(&["--undo", key]);
    assert!(items(&a.inbox(&[])).is_empty());
    let cleared = a.inbox(&["--clear", key]);
    assert!(cleared["personal"].is_null());
    assert_eq!(cleared["hidden"], false);
    assert_eq!(only(&a.inbox(&[]))["can_undo"], true);
    a.inbox(&["--undo", key]);
    assert_eq!(only(&a.inbox(MARKED))["personal"]["state"], "ignored");

    let mut damaged = fs::read(a.marks()).unwrap();
    damaged.truncate(damaged.len() / 2);
    fs::write(a.marks(), &damaged).unwrap();
    for action in ["--check", "--clear", "--undo"] {
        a.reject(&[action, key]);
        assert_eq!(fs::read(a.marks()).unwrap(), damaged);
    }
}

#[test]
fn new_failures_and_corrections_reopen_checked_work_and_invalidate_stale_actions() {
    let a = Archive::single();
    let mut key = id(only(&a.inbox(&[]))).to_owned();
    a.inbox(&["--check", &key]);
    for (name, time, prompt, answer, reason, state) in [
        (
            "later",
            10,
            "再次核对。",
            "CedarLaunch 自动启动验证失败。",
            "new_pending",
            "pending",
        ),
        (
            "change",
            20,
            "改一下，CedarLaunch 自动启动改为默认关闭。",
            "收到。",
            "user_update",
            "changed",
        ),
    ] {
        a.session(name, CWD, time, prompt, answer);
        a.cli(&["build", "--json"]);
        let active = a.inbox(&[]);
        let item = only(&active);
        assert_eq!(item["status"], state);
        assert_eq!(item["personal"]["state"], "checked");
        assert_eq!(item["hidden"], false);
        assert_eq!(item["needs_review"], true);
        assert_eq!(item["review_reason"], reason);
        assert_eq!(id(only(&a.inbox(REVIEW))), id(item));
        assert_eq!(id(only(&a.inbox(MARKED))), id(item));
        assert_ne!(id(item), key);
        let prior = fs::read(a.marks()).unwrap();
        a.reject(&["--check", &key]);
        assert_eq!(fs::read(a.marks()).unwrap(), prior);
        key = id(item).to_owned();
        let checked = a.inbox(&["--check", &key]);
        assert_eq!(checked["needs_review"], false);
        assert_eq!(checked["hidden"], true);
        assert!(items(&a.inbox(REVIEW)).is_empty());
        assert!(items(&a.inbox(&[])).is_empty());
    }
}

#[test]
fn postponed_item_reappears_when_due_without_an_index_refresh() {
    let a = Archive::single();
    let report = a.inbox(&[]);
    let key = id(only(&report));
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let before = now();
    let week = a.inbox(&["--later", key, "--until", "7d"]);
    let until = week["personal"]["until"].as_u64().unwrap();
    assert!((before + 7 * 86400..=now() + 7 * 86400).contains(&until));
    assert_eq!(week["personal"]["state"], "later");
    assert!(items(&a.inbox(&[])).is_empty());
    assert!(items(&a.inbox(REVIEW)).is_empty());
    let short = a.inbox(&["--later", key, "--until", "1s"]);
    let due = short["personal"]["until"].as_u64().unwrap();
    assert!(due <= now() + 1);
    std::thread::sleep(Duration::from_secs(due.saturating_sub(now())));
    let review = a.inbox(REVIEW);
    let item = only(&review);
    assert_eq!(item["review_reason"], "due");
    assert_eq!(item["hidden"], false);
    assert_eq!(item["needs_review"], true);
    assert_eq!(only(&a.inbox(&[]))["review_reason"], "due");
}

#[test]
fn aged_due_item_survives_both_windows_with_only_its_original_evidence() {
    let a = Archive::new();
    a.session("older", CWD, 0, "核对。", "CedarLaunch 历史入口尚未验证。");
    a.session(
        "original",
        CWD,
        10,
        "核对。",
        &format!("{OPEN}CedarLaunch 手动启动尚未验证。"),
    );
    a.cli(&["build", "--json"]);
    let before = a.inbox(&[]);
    assert_eq!(items(&before).len(), 3);
    let target = items(&before)
        .iter()
        .find(|item| first_event(&before, item)["text"] == OPEN)
        .unwrap();
    let key = id(target);
    let original = first_event(&before, target);
    let later = a.inbox(&["--later", key, "--until", "1s"]);
    let due = later["personal"]["until"].as_u64().unwrap();
    for i in 1..=64 {
        a.session(
            &format!("unrelated-{i}"),
            CWD,
            10 + i * 5,
            "你好。",
            "收到。",
        );
        if i != 24 && i != 64 {
            continue;
        }
        a.cli(&["build", "--json"]);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::thread::sleep(Duration::from_secs(due.saturating_sub(now)));
        for flags in [&[][..], REVIEW, MARKED] {
            let report = a.inbox(flags);
            let item = only(&report);
            assert_eq!(item["review_reason"], "due");
            assert_eq!(id(item), key);
            assert_eq!(report["events"], json!([original]));
        }
    }
    let deep = a.inbox(&["--deep", "--view", "review"]);
    let event = first_event(&deep, only(&deep));
    assert_eq!(event, original);
    let at = event["reference"].as_str().unwrap();
    let opened = a.cli(&["show", "codex:original", "--at", at]);
    assert!(
        opened.contains("已校验") && opened.contains(OPEN),
        "{opened}"
    );
    a.inbox(&["--undo", key]);
    assert!(items(&a.inbox(MARKED)).is_empty());
    assert!(items(&a.inbox(&[])).is_empty());
}

#[test]
fn aged_mark_treats_the_sqlite_row_id_as_a_hint_and_verifies_the_original() {
    let a = Archive::new();
    a.session("decoy", CWD, 0, "核对。", OPEN);
    a.session("original", CWD, 10, "核对。", OPEN);
    a.session("newer", CWD, 20, "你好。", "收到。");
    a.cli(&["build", "--json"]);
    let before = a.inbox(&["--limit", "2"]);
    let key = id(only(&before));
    assert_eq!(before["events"][0]["session_id"], "codex:original");
    a.inbox(&["--limit", "2", "--check", key]);

    let db = rusqlite::Connection::open(a.0.path().join("kb/_system/engram.db")).unwrap();
    let doc_id = |id| {
        db.query_row(
            "SELECT doc_id FROM sessions WHERE canonical_id=?1",
            [id],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    let original = doc_id("codex:original");
    let decoy = doc_id("codex:decoy");
    // An unchecked row ID would open this unrelated transcript and fail to decode it.
    assert_eq!(
        db.execute(
            "UPDATE source_records SET asst_json='invalid' WHERE canonical_id='codex:decoy'",
            [],
        )
        .unwrap(),
        1
    );
    drop(db);

    let mut marks: Value = serde_json::from_slice(&fs::read(a.marks()).unwrap()).unwrap();
    assert_eq!(
        marks["entries"][0]["current"]["origin"]["anchors"][0]["doc_id"],
        original
    );
    for hint in [Some(original), Some(decoy), Some(i64::MAX), None] {
        let anchor = marks["entries"][0]["current"]["origin"]["anchors"][0]
            .as_object_mut()
            .unwrap();
        if let Some(id) = hint {
            anchor.insert("doc_id".to_owned(), json!(id));
        } else {
            anchor.remove("doc_id");
        }
        let bytes = serde_json::to_vec(&marks).unwrap();
        fs::write(a.marks(), &bytes).unwrap();
        let found = a.inbox(&["--limit", "1", "--view", "marked"]);
        assert_eq!(id(only(&found)), key);
        assert_eq!(found["events"], before["events"]);
        assert_eq!(found["coverage"]["recovered_items"], 1);
        assert_eq!(found["coverage"]["unavailable_marks"], 0);
        assert_eq!(fs::read(a.marks()).unwrap(), bytes);
    }
}

#[test]
fn aged_checked_item_respects_project_time_and_agent_filters() {
    let a = Archive::single();
    let first = a.inbox(&[]);
    let key = id(only(&first));
    a.inbox(&["--check", key]);
    a.session("other", OTHER, 5, "核对。", OPEN);
    a.session("newer", CWD, 10, "你好。", "收到。");
    a.cli(&["build", "--json"]);
    let marked = a.inbox(&["--limit", "1", "--view", "marked"]);
    assert_eq!(id(only(&marked)), key);
    assert_eq!(only(&marked)["hidden"], true);
    for filter in [["--since", "2027-01-01"], ["--agent", "claude"]] {
        let report = a.inbox(&["--view", "marked", filter[0], filter[1]]);
        assert!(items(&report).is_empty());
        assert_eq!(report["events"], json!([]));
        a.reject(&["--clear", key, filter[0], filter[1]]);
    }
    let other: Value =
        serde_json::from_str(&a.cli(&["inbox", "--cwd", OTHER, "--view", "marked", "--json"]))
            .unwrap();
    assert!(items(&other).is_empty());
    assert_eq!(other["events"], json!([]));
    a.inbox(&["--limit", "1", "--clear", key]);
    assert!(items(&a.inbox(MARKED)).is_empty());
}

#[test]
fn marks_invalidate_in_flight_pages_even_when_the_all_view_retains_the_item() {
    let a = Archive::new();
    let answer = (0..12)
        .map(|i| format!("CedarLaunch 组件{i}真机重启尚未验证。"))
        .collect::<String>();
    a.session("batch", CWD, 0, "盘点各组件。", &answer);
    a.cli(&["build", "--json"]);
    let active = a.inbox(&["--max-tokens", "500"]);
    let all = a.inbox(&["--view", "all", "--max-tokens", "500"]);
    let next_active = active["next_cursor"].as_str().unwrap();
    let next_all = all["next_cursor"].as_str().unwrap();
    let key = id(&items(&active)[0]);
    a.inbox(&["--ignore", key]);
    a.reject(&["--cursor", next_active]);
    a.reject(&["--view", "all", "--cursor", next_all]);
    let remaining = a.inbox(&["--max-tokens", "6000"]);
    assert_eq!(items(&remaining).len(), 11);
    assert!(items(&remaining).iter().all(|item| id(item) != key));
}

#[test]
fn formatting_and_equivalent_pending_labels_merge_without_hiding_device_or_version() {
    let a = Archive::new();
    a.session(
        "first",
        CWD,
        0,
        "核对。",
        "待验证：**CedarLaunch v1 真机重启**。",
    );
    a.session(
        "second",
        CWD,
        10,
        "继续。",
        "1. `CedarLaunch` v1 的真机重启仍需要验证。",
    );
    a.session("third",CWD,20,"检查。","- [ ] CedarLaunch v1 真机重启待回归。\nCedarLaunch v1 模拟器重启尚未验证。\nCedarLaunch v2 真机重启尚未验证。");
    a.cli(&["build", "--json"]);
    let report = a.inbox(&[]);
    assert_eq!(items(&report).len(), 3, "{report}");
    assert_eq!(report["coverage"]["cross_session_items"], 1);
    let group = items(&report)
        .iter()
        .find(|i| i["evidence"].as_array().unwrap().len() == 3)
        .unwrap();
    assert_eq!(group["status"], "pending");
    for n in group["evidence"].as_array().unwrap() {
        let e = &report["events"][n.as_u64().unwrap() as usize];
        assert!(e["text"].as_str().unwrap().contains("真机重启"));
        let quote = a.cli(&[
            "show",
            e["session_id"].as_str().unwrap(),
            "--at",
            e["reference"].as_str().unwrap(),
        ]);
        assert!(quote.contains("已校验"));
    }
    let key = id(group);
    a.inbox(&["--ignore", key]);
    assert_eq!(items(&a.inbox(&[])).len(), 2);
    a.session(
        "failed",
        CWD,
        30,
        "继续。",
        "CedarLaunch v1 真机重启验证失败。",
    );
    a.cli(&["build", "--json"]);
    let review = a.inbox(&["--view", "review"]);
    assert_eq!(only(&review)["review_reason"], "new_pending");
    assert_eq!(only(&review)["evidence"].as_array().unwrap().len(), 4);
    a.reject(&["--check", key]);
}

#[test]
fn widening_a_window_does_not_turn_an_old_failure_into_a_new_one() {
    let a = Archive::new();
    a.session("failed", CWD, 0, "核对。", "CedarLaunch 自动启动验证失败。");
    a.session(
        "fixed",
        CWD,
        10,
        "再检查。",
        "已实现 CedarLaunch 自动启动。",
    );
    a.cli(&["build", "--json"]);
    let latest = a.inbox(&["--limit", "1"]);
    a.inbox(&["--limit", "1", "--check", id(only(&latest))]);
    assert!(items(&a.inbox(&["--deep", "--view", "review"])).is_empty());
    assert!(items(&a.inbox(&["--deep"])).is_empty());
    a.session(
        "again",
        CWD,
        20,
        "再检查。",
        "CedarLaunch 自动启动验证失败。",
    );
    a.cli(&["build", "--json"]);
    assert_eq!(
        only(&a.inbox(&["--deep", "--view", "review"]))["review_reason"],
        "new_pending"
    );
}

#[test]
fn a_new_failure_at_the_same_timestamp_reopens_even_if_sorted_before_the_old_one() {
    let a = Archive::single();
    let before = a.inbox(&[]);
    a.inbox(&["--ignore", id(only(&before))]);
    a.session("aaa", CWD, 0, "重测。", "CedarLaunch 自动启动验证失败。");
    a.cli(&["build", "--json"]);
    let alert = a.inbox(&["--view", "review"]);
    assert_eq!(only(&alert)["review_reason"], "new_pending");
    assert_eq!(only(&alert)["status"], "uncertain");
    let key = id(only(&alert));
    a.inbox(&["--check", key]);
    assert!(items(&a.inbox(&[])).is_empty());
    a.inbox(&["--undo", key]);
    assert_eq!(only(&a.inbox(&[]))["needs_review"], true);
}

#[test]
fn legacy_marks_can_be_reanchored_and_missing_quotes_are_not_substituted() {
    let a = Archive::single();
    let report = a.inbox(&[]);
    let key = id(only(&report));
    a.inbox(&["--check", key]);
    let mut legacy: Value = serde_json::from_slice(&fs::read(a.marks()).unwrap()).unwrap();
    legacy["entries"][0]["current"]
        .as_object_mut()
        .unwrap()
        .remove("origin");
    fs::write(a.marks(), serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert_eq!(id(only(&a.inbox(MARKED))), key);
    a.inbox(&["--check", key]);
    a.session("other", CWD, 5, "你好。", "收到。");
    a.cli(&["build", "--force", "--json"]);
    let pinned = a.inbox(&["--limit", "1", "--view", "marked"]);
    assert_eq!(pinned["coverage"]["recovered_items"], 1);
    assert_eq!(id(only(&pinned)), key);
    let file = fs::read(a.marks()).unwrap();
    a.session(
        "original",
        CWD,
        0,
        "核对启动配置。",
        "CedarLaunch 自动启动验证通过。",
    );
    a.cli(&["build", "--force", "--json"]);
    let missing = a.inbox(&["--limit", "1", "--view", "marked"]);
    assert!(items(&missing).is_empty());
    assert_eq!(missing["coverage"]["unavailable_marks"], 1);
    assert_eq!(missing["coverage"]["recovered_items"], 0);
    assert_eq!(
        a.inbox(&["--agent", "claude", "--view", "marked"])["coverage"]["unavailable_marks"],
        0
    );
    a.reject(&["--limit", "1", "--ignore", key]);
    assert_eq!(fs::read(a.marks()).unwrap(), file);
}
