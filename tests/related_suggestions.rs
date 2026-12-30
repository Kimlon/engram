//! Only compare scoped, independently citable user statements from the snapshot.
use chrono::Utc;
use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

const LEFT: &str = "今后 登录态 缓存 必须手动清理。";
const RIGHT: &str = "以后每次必须手动清理 auth cache。";

struct Archive(TempDir);

impl Archive {
    fn new(min_sessions: usize) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("sessions")).unwrap();
        let config = json!({
            "kb_root":root.join("kb"),"sources_only":true,
            "sources":[{"agent":"codex","root":root.join("sessions")}],
            "gate":{"min_sessions":min_sessions,"min_compression":0,"min_payoff":0},
            "synonyms":[["货号","商品编码"]]
        });
        fs::write(root.join("config.json"), config.to_string()).unwrap();
        Self(dir)
    }

    fn session(&self, id: &str, project: &str, days: i64, user: &str) {
        let ts = Utc::now().timestamp() - 86400 * days;
        let lines = [
            json!({"type":"session_meta","timestamp":ts,"payload":{"session_id":id,"cwd":project}}),
            json!({"type":"response_item","timestamp":ts+1,
                "payload":{"type":"message","role":"user","content":user}}),
            json!({"type":"response_item","timestamp":ts+2,
                "payload":{"type":"message","role":"assistant","phase":"final_answer",
                "content":"今后 登录态 缓存 必须自动清理。"}}),
        ];
        fs::write(
            self.0.path().join(format!("sessions/rollout-{id}.jsonl")),
            lines.map(|v| v.to_string()).join("\n") + "\n",
        )
        .unwrap();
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

    fn memory(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.cli(&[&["memory", "--cwd", "/work/shop"][..], args].concat()))
            .unwrap()
    }
}

#[test]
fn related_keeps_two_original_quotes_with_different_sessions_and_does_not_promote() {
    let a = Archive::new(1);
    a.session("old", "/work/shop", 45, LEFT);
    a.session("fresh", "/work/shop", 2, RIGHT);
    a.session(
        "other",
        "/work/shop-old",
        3,
        "今后 登录态 缓存 需要定期清理。",
    );
    a.cli(&["build", "--quiet"]);
    let initial = a.memory(&["suggest"]);
    assert_eq!(initial.as_array().unwrap().len(), 2);
    assert!(initial
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["level"] == "single"));
    let related = a.memory(&["suggest", "--related"]);
    assert_eq!(related["reviewed"], 2);
    assert_eq!(related["omitted_pairs"], 0);
    assert_eq!(related["pairs"].as_array().unwrap().len(), 1, "{related}");
    let pair = &related["pairs"][0];
    assert!(pair["shared_terms"]
        .as_array()
        .unwrap()
        .contains(&json!(["auth", "登录态"])));
    assert!(pair["shared_terms"]
        .as_array()
        .unwrap()
        .contains(&json!(["cache", "缓存"])));
    for (side, id, text) in [(0, "codex:fresh", RIGHT), (1, "codex:old", LEFT)] {
        let quote = &pair["evidence"][side];
        assert_eq!(quote["text"], text);
        assert_eq!(quote["session_id"], id);
        let at = quote["reference"].as_str().unwrap();
        assert!(a.cli(&["show", id, "--at", at]).contains(text));
    }
    assert_eq!(
        a.memory(&["suggest", "--related", "--since", "30d"])["pairs"],
        json!([])
    );
    assert!(!a
        .run(&["memory", "suggest", "--rules", "--related"])
        .status
        .success());
    assert_eq!(a.memory(&["suggest"]), initial);
    assert!(!a.0.path().join("kb/_system/memory.json").exists());
}

#[test]
fn related_excludes_same_session_generic_phrases_and_mismatched_objects() {
    let a = Archive::new(1);
    for (index, text) in [
        "今后每次必须检查项目配置。",
        "以后每次必须检查项目配置和版本。",
        "今后每次必须检查登录态。",
        "今后每次必须检查认证。",
        "以后 ReaderCache v1.2.0 登录态 缓存 必须清理。",
        "以后 ReaderCache v1.2.1 登录态 缓存 必须清理。",
        "以后 ReaderStore v1.2.0 登录态 缓存 必须清理。",
        "每次必须检查 `timeout` 输入框 数据库 缓存。",
        "每次必须检查 `retry` 输入框 数据库 缓存。",
        "今后 证书 档案 禁止复制。今后 证书 档案 必须加密。",
    ]
    .iter()
    .enumerate()
    {
        a.session(&format!("s{index}"), "/work/shop", index as i64 + 1, text);
    }
    a.cli(&["build", "--quiet"]);
    let report = a.memory(&["suggest", "--related"]);
    assert_eq!(report["reviewed"], 11, "{report}");
    assert_eq!(report["pairs"], json!([]), "{report}");
}

#[test]
fn related_preserves_disagreements_and_skips_saved_or_withdrawn_quotes() {
    let a = Archive::new(1);
    let text = "今后 商品编码 缓存 必须开启。";
    a.session("earlier", "/work/shop", 4, text);
    a.session("later", "/work/shop", 2, "以后 货号 缓存 必须关闭。");
    a.cli(&["build", "--quiet"]);
    let report = a.memory(&["suggest", "--related"]);
    assert!(report["notice"].as_str().unwrap().contains("矛盾"));
    let pair = &report["pairs"][0];
    assert_eq!(pair["evidence"][1]["text"], text, "{report}");
    assert!(pair["evidence"][0]["text"]
        .as_str()
        .unwrap()
        .contains("关闭"));
    assert!(pair["shared_terms"]
        .as_array()
        .unwrap()
        .contains(&json!(["货号", "商品编码"])));
    let at = pair["evidence"][1]["reference"].as_str().unwrap();
    let record = a.memory(&[
        "add",
        "itemcache",
        "禁止暴露历史配置。",
        "--kind",
        "rule",
        "--session",
        "codex:earlier",
        "--at",
        at,
    ]);
    assert_eq!(a.memory(&["suggest", "--related"])["pairs"], json!([]));
    a.memory(&["revoke", record["id"].as_str().unwrap()]);
    assert_eq!(a.memory(&["suggest", "--related"])["pairs"], json!([]));
}

#[test]
fn dormant_snapshot_is_not_refreshed_by_the_new_view() {
    let a = Archive::new(3);
    a.session("old", "/work/shop", 6, LEFT);
    a.session("recent", "/work/shop", 5, RIGHT);
    a.cli(&["build", "--quiet"]);
    a.session("unbuilt", "/work/shop", 2, "今后 登录态 缓存 禁止清理。");
    let blocked = a.run(&["memory", "--cwd", "/work/shop", "suggest", "--related"]);
    assert_eq!(blocked.status.code(), Some(3), "{blocked:?}");
    let gate: Value = serde_json::from_slice(&blocked.stdout).unwrap();
    assert_eq!(gate["status"], "dormant");
    assert_eq!(gate["pairs"], json!([]));
    let forced = a.memory(&["suggest", "--related", "--force-gate"]);
    assert_eq!(forced["reviewed"], 2);
    assert_eq!(forced["pairs"].as_array().unwrap().len(), 1);
}

#[test]
fn two_statements_in_one_prompt_need_an_independent_openable_source() {
    let a = Archive::new(1);
    let masked = format!("sample-13{}", "0".repeat(9));
    a.session(&masked, "/work/shop", 5, LEFT);
    a.session("both", "/work/shop", 1, &format!("{LEFT}{RIGHT}"));
    a.session(
        "hidden",
        "/work/shop",
        2,
        "今后 登录态 缓存 必须清理 [REDACTED]。",
    );
    a.cli(&["build", "--quiet"]);
    let report = a.memory(&["suggest", "--related"]);
    assert_eq!(report["reviewed"], 2);
    assert!(!report.to_string().contains(&masked));
    let pair = &report["pairs"][0];
    let quote = &pair["evidence"][0];
    let id = quote["session_id"].as_str().unwrap();
    assert!(id.starts_with("@engram-"), "{report}");
    assert_eq!(pair["evidence"][1]["session_id"], "codex:both");
    assert!(a
        .cli(&["show", id, "--at", quote["reference"].as_str().unwrap()])
        .contains(LEFT));
}

#[test]
fn many_rewordings_are_bounded_and_omissions_are_counted() {
    let a = Archive::new(1);
    for (i, word) in ["每次", "今后", "以后", "往后", "长期", "默认", "始终"]
        .iter()
        .enumerate()
    {
        a.session(
            &format!("s{i}"),
            "/work/shop",
            i as i64 + 1,
            &format!("{word} 登录态 缓存 必须清理。"),
        );
    }
    a.cli(&["build", "--quiet"]);
    let report = a.memory(&["suggest", "--related"]);
    assert_eq!(report["reviewed"], 7);
    assert_eq!(report["pairs"].as_array().unwrap().len(), 20);
    assert_eq!(report["omitted_pairs"], 1);
    assert_eq!(a.memory(&["suggest", "--related"]), report);
}
