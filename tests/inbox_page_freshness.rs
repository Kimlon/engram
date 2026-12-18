//! Recheck a live cursor through both a new CLI process and the same MCP handler.
use engram::{config::Config, mcp::handle_rpc_checked};
use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

const CWD: &str = "/work/fern";
const OTHER: &str = "/archive/fern";
const INBOX: &[&str] = &["inbox", "--cwd", CWD, "--limit", "1"];
const PAGE: &[&str] = &["--catch-up", "--max-tokens", "600"];

struct Archive(TempDir, Config);

fn batch(label: &str) -> String {
    (0..16)
        .map(|n| format!("FernDesk {label}组件{n}真机重启尚未验证。"))
        .collect()
}

impl Archive {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let sources = dir.path().join("sessions");
        fs::create_dir(&sources).unwrap();
        let path = dir.path().join("config.json");
        let cfg = json!({"kb_root":dir.path().join("kb"),"sources_only":true,
            "sources":[{"agent":"codex","root":sources}],
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
        fs::write(&path, cfg.to_string()).unwrap();
        let a = Self(dir, Config::load(Some(&path)).unwrap());
        a.session("tip", CWD, 14, "FernDesk 自动启动尚未验证。");
        a.json(&["build"]);
        a.json(&[INBOX, &["--checkpoint"]].concat());
        // Both batches fall outside the recent window. The older batch is
        // absent from the first page but is part of the cursor's scope.
        a.session("older", CWD, 0, &batch("旧版"));
        a.session("newer", CWD, 7, &batch("新版"));
        a.session("twin", OTHER, 7, &batch("新版"));
        a.json(&["build"]);
        a
    }

    fn session(&self, id: &str, cwd: &str, day: u64, answer: &str) {
        let ts = 1_796_083_200 + day * 86400; // 2026-12-01 UTC
        let meta =
            json!({"type":"session_meta","timestamp":ts,"payload":{"session_id":id,"cwd":cwd}});
        let user = json!({"type":"response_item","timestamp":ts+1,
            "payload":{"type":"message","role":"user","content":"请核对。"}});
        let reply = json!({"type":"response_item","timestamp":ts+2,
            "payload":{"type":"message","role":"assistant","phase":"final_answer","content":answer}});
        fs::write(
            self.0.path().join(format!("sessions/rollout-{id}.jsonl")),
            format!("{meta}\n{user}\n{reply}\n"),
        )
        .unwrap();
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

    fn mcp(&self, cursor: Option<&str>) -> Value {
        let mut args = json!({"cwd":CWD,"limit":1,"catch_up":true,"max_tokens":600});
        if let Some(token) = cursor {
            args["cursor"] = json!(token);
        }
        handle_rpc_checked(
            &self.1,
            self.1.kb_root.as_ref(),
            "tools/call",
            &json!({"name":"engram_inbox","arguments":args}),
        )
        .unwrap()
    }

    fn first(&self, count: usize) -> String {
        let page = self.json(&[INBOX, PAGE].concat());
        assert_eq!(page["coverage"]["total_items"], count);
        let token = page["next_cursor"].as_str().unwrap();
        let rpc = self.mcp(None);
        assert!(rpc["content"][0]["text"].as_str().unwrap().contains(token));
        assert_eq!(self.mcp(Some(token))["isError"], false);
        token.to_owned()
    }

    fn reject(&self, token: &str) {
        let out = self.run(&[INBOX, PAGE, &["--cursor", token]].concat());
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("cursor"),
            "{out:?}"
        );
        assert_eq!(self.mcp(Some(token))["isError"], true);
    }
}

#[test]
fn replacing_an_unseen_batch_or_rebuilding_invalidates_the_cursor() {
    let a = Archive::new();
    let cursor = a.first(32);
    a.session("older", CWD, 0, &batch("改版"));
    a.json(&["build"]);
    a.reject(&cursor);
    let next = a.first(32);
    let tail = a.json(
        &[
            INBOX,
            &["--catch-up", "--max-tokens", "6000", "--cursor", &next],
        ]
        .concat(),
    );
    let older: Vec<_> = tail["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["session_id"] == "codex:older")
        .collect();
    assert_eq!(older.len(), 16);
    assert!(older
        .iter()
        .all(|e| e["text"].as_str().unwrap().contains("改版")));
    a.json(&["build", "--force"]);
    a.reject(&next);
    a.first(32);
}

#[test]
fn rebinding_a_backfilled_session_respects_project_and_time_filters() {
    let a = Archive::new();
    let cursor = a.first(32);
    a.json(&["workspace", "bind", "codex:older", "--cwd", OTHER]);
    a.reject(&cursor);
    a.first(16);
    let check = |cwd, extra: &[&str], expected: &[(&str, usize)]| {
        let args = ["inbox", "--cwd", cwd, "--max-tokens", "6000"];
        let page = a.json(&[args.as_slice(), extra].concat());
        let events = page["events"].as_array().unwrap();
        assert!(events.iter().all(|e| e["cwd"] == cwd));
        assert_eq!(events.len(), expected.iter().map(|(_, n)| n).sum::<usize>());
        for &(id, count) in expected {
            assert_eq!(
                events.iter().filter(|e| e["session_id"] == id).count(),
                count
            );
        }
    };
    check(CWD, &[], &[("codex:newer", 16), ("codex:tip", 1)]);
    check(OTHER, &[], &[("codex:older", 16), ("codex:twin", 16)]);
    check(OTHER, &["--since", "2026-12-05"], &[("codex:twin", 16)]);

    // The two dates select precisely the same events.
    let scope = |cwd, date| {
        [
            "inbox",
            "--cwd",
            cwd,
            "--since",
            date,
            "--max-tokens",
            "600",
        ]
    };
    let recent = a.json(&scope(OTHER, "2026-12-05"));
    let token = recent["next_cursor"].as_str().unwrap();
    for args in [scope(CWD, "2026-12-05"), scope(OTHER, "2026-12-06")] {
        let out = a.run(&[args.as_slice(), &["--cursor", token]].concat());
        assert!(!out.status.success(), "{out:?}");
    }
}

#[test]
fn a_mark_its_deadline_and_a_new_baseline_each_invalidate_catch_up() {
    let a = Archive::new();
    let original = a.first(32);
    let tip = a.json(INBOX);
    let id = tip["items"][0]["item_id"].as_str().unwrap();
    a.json(&[INBOX, &["--later", id, "--until", "7d"]].concat());
    a.reject(&original);
    let mark = a.json(&[INBOX, &["--later", id, "--until", "3s"]].concat());
    let due = UNIX_EPOCH + Duration::from_secs(mark["personal"]["until"].as_u64().unwrap());
    let hidden = a.first(32);
    if let Ok(remaining) = due.duration_since(SystemTime::now()) {
        std::thread::sleep(remaining);
    }
    a.reject(&hidden);
    let expired = a.first(33);
    let page = a.json(&[INBOX, PAGE].concat());
    assert_eq!(page["items"][0]["item_id"], id);
    assert_eq!(page["items"][0]["change_reason"], "due");
    a.json(&[INBOX, &["--checkpoint"]].concat());
    a.reject(&expired);
    assert_eq!(a.json(&[INBOX, PAGE].concat())["items"], json!([]));
    a.json(&[INBOX, &["--undo-checkpoint"]].concat());
    a.first(33);
}
