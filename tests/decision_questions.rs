use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

const TOPIC: &str = "CedarLaunch";
const CWD: &str = "/work/cedar";
const START: u64 = 1_796_083_200;

fn cli(dir: &TempDir, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_engram"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .args(["--config", "config.json"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?} {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn report(dir: &TempDir, args: &[&str]) -> Value {
    let mut args = args.to_vec();
    args.extend(["--cwd", CWD, "--json"]);
    serde_json::from_str(&cli(dir, &args)).unwrap()
}

fn archive(seed: impl FnOnce(&Path)) -> TempDir {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    seed(&src);
    let cfg = json!({"kb_root":dir.path().join("kb"),"sources_only":true,
        "sources":[{"agent":"codex","root":src}],
        "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
    fs::write(dir.path().join("config.json"), cfg.to_string()).unwrap();
    cli(&dir, &["build", "--json"]);
    dir
}

fn session(src: &Path, id: &str, start: u64, turns: &[(&str, &str)]) {
    let timed = turns
        .iter()
        .enumerate()
        .map(|(i, &(role, text))| (start + i as u64 + 1, role, text));
    timed_session(src, id, CWD, start, timed);
}

fn timed_session<'a>(
    src: &Path,
    id: &str,
    cwd: &str,
    start: u64,
    turns: impl IntoIterator<Item = (u64, &'a str, &'a str)>,
) {
    let meta = json!({"type":"session_meta","timestamp":start,
        "payload":{"session_id":id,"cwd":cwd}});
    let mut lines = format!("{meta}\n");
    for (timestamp, role, content) in turns {
        let mut payload = json!({"type":"message","role":role,"content":content});
        if role == "assistant" {
            payload["phase"] = json!("final_answer");
        }
        let row = json!({"type":"response_item","timestamp":timestamp,"payload":payload});
        lines.push_str(&format!("{row}\n"));
    }
    fs::write(src.join(format!("rollout-{id}.jsonl")), lines).unwrap();
}

#[test]
fn completed_user_change_keeps_its_quote_when_the_sentence_ends_in_a_question() {
    let prefix = "📌 补充一下。\n";
    let message =
        format!("{prefix}我已经把 CedarLaunch 登录方式换成口令了，界面还是旧的，怎么处理？");
    let dir = archive(|src| session(src, "change", START, &[("user", &message)]));
    let timeline = report(&dir, &["decisions", TOPIC]);
    let updates: Vec<_> = timeline["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "user_update")
        .collect();
    assert_eq!(updates.len(), 1, "{timeline}");
    let update = updates[0];
    assert_eq!(
        update["location"],
        format!("prompt #0 @ char {}", prefix.chars().count())
    );
    let quote = update["text"].as_str().unwrap();
    assert_eq!(quote, "我已经把 CedarLaunch 登录方式换成口令了");
    assert!(message[prefix.len()..].starts_with(quote));
    let at = update["reference"].as_str().unwrap();
    let opened = cli(&dir, &["show", "codex:change", "--at", at]);
    assert!(
        opened.contains("已校验") && opened.contains(quote),
        "{opened}"
    );

    let inbox = report(&dir, &["inbox"]);
    let items = inbox["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{inbox}");
    assert_eq!(items[0]["status"], "changed");
    let index = items[0]["evidence"][0].as_u64().unwrap() as usize;
    assert_eq!(inbox["events"][index]["reference"], at);
}

#[test]
fn proposals_hypotheticals_and_quoted_examples_do_not_create_changes() {
    let dir = archive(|src| {
        session(
            src,
            "questions",
            START,
            &[
                ("user", "要不要把 CedarLaunch 登录方式换成口令？"),
                ("user", "你是不是已经把 CedarLaunch 登录方式换成口令了？"),
                (
                    "user",
                    "如果我已经把 CedarLaunch 登录方式换成口令了，怎么办？",
                ),
                ("user", "怎么把 CedarLaunch 登录方式改为口令？"),
                (
                    "user",
                    "我已经把 CedarLaunch 登录方式换成口令了吗，界面怎么还是旧的？",
                ),
                (
                    "user",
                    "“我已经把 CedarLaunch 登录方式换成口令了”是什么意思？",
                ),
                (
                    "user",
                    "> 我已经把 CedarLaunch 登录方式换成口令了，下一步怎么办？",
                ),
                (
                    "user",
                    "```text\n我已经把 CedarLaunch 登录方式换成口令了，下一步怎么办？\n```",
                ),
            ],
        )
    });
    let timeline = report(&dir, &["decisions", TOPIC]);
    let events = timeline["events"].as_array().unwrap();
    assert!(events.iter().any(|e| e["kind"] == "request"), "{timeline}");
    assert!(
        events.iter().all(|e| e["kind"] != "user_update"),
        "{timeline}"
    );
    let inbox = report(&dir, &["inbox"]);
    assert_eq!(inbox["items"], json!([]), "{inbox}");
}

#[test]
fn a_follow_up_about_a_different_topic_cannot_inherit_the_change() {
    let dir = archive(|src| {
        session(
            src,
            "split",
            START,
            &[(
                "user",
                "我已经把 OtherLaunch 换成口令了，CedarLaunch 怎么配置？",
            )],
        )
    });
    let query = report(&dir, &["decisions", TOPIC]);
    assert!(
        query["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["kind"] != "user_update"),
        "{query}"
    );
    let actual = report(&dir, &["decisions", "OtherLaunch"]);
    let change = actual["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "user_update")
        .unwrap();
    assert_eq!(change["text"], "我已经把 OtherLaunch 换成口令了");
    let inbox = report(&dir, &["inbox"]);
    assert_eq!(inbox["events"][0]["reference"], change["reference"]);
    assert!(!inbox.to_string().contains(TOPIC));
}

#[test]
fn middle_turn_implementation_beats_repeated_questions_within_existing_limits() {
    let query = "CedarLaunch 后来做了哪些修改？";
    let dir = archive(|src| {
        for n in 0..16 {
            session(
                src,
                &format!("question-{n}"),
                START + 100 + n,
                &[
                    ("user", query),
                    (
                        "assistant",
                        "CedarLaunch 是启动开关。CedarLaunch 位于设置页。",
                    ),
                ],
            );
        }
        // Enough unrelated decisions to bury the relevant answer in both
        // the recent assistant messages and the stored conclusion sample.
        let later = (0..16)
            .map(|i| format!("最终决定，ArchiveSort 第{i}页采用分段缓存。"))
            .collect::<Vec<_>>();
        let mut turns = vec![
            ("user", "先核对设置页的配色。"),
            ("assistant", "页面使用深色背景。"),
            ("user", "再处理登录入口。"),
            (
                "assistant",
                "已修改 CedarLaunch 登录入口，已实现 CedarLaunch 口令回退。",
            ),
        ];
        for answer in &later {
            turns.extend([("user", "继续整理文档。"), ("assistant", answer.as_str())]);
        }
        session(src, "patch", START, &turns);
        timed_session(
            src,
            "other",
            "/work/cedar-next",
            START + 300,
            [
                (START + 301, "user", query),
                (
                    START + 302,
                    "assistant",
                    "已实现 CedarLaunch 外部项目配置。",
                ),
            ],
        );
    });
    let search = report(&dir, &["search", TOPIC, "--limit", "24"]);
    let index = search["hits"]
        .as_array()
        .unwrap()
        .iter()
        .position(|h| h["canonical_id"] == "codex:patch")
        .unwrap();
    assert!(index >= 12, "ordinary search rank {}", index + 1);
    let check = |filters: &[&str]| {
        let mut found = Vec::new();
        for (args, limit) in [
            (&["decisions", query][..], 6),
            (&["decisions", query, "--deep"][..], 12),
        ] {
            let results = report(&dir, &[args, filters].concat());
            let events = results["events"].as_array().unwrap();
            assert!(events.iter().all(|e| e["cwd"] == CWD && e["origin"]["ts"].as_f64().unwrap() >= START as f64), "{results}");
            let sessions = events
                .iter()
                .map(|e| e["session_id"].as_str().unwrap())
                .collect::<HashSet<_>>();
            assert_eq!(sessions.len(), limit, "{sessions:?}");
            found.push(events.iter().any(|e| {
                e["session_id"] == "codex:patch"
                    && e["kind"] == "implementation"
                    && e["origin"]["index"] == 1
                    && e["text"].as_str().unwrap().contains("CedarLaunch")
            }));
        }
        assert_eq!(found, [true, true], "ordinary and deep trace");
    };
    check(&[]);
    // The recent question keeps this session in scope. Its old implementation
    // must neither take the implementation slot nor appear in the answer.
    let old = 1_704_067_200;
    timed_session(
        &dir.path().join("sessions"),
        "carried",
        CWD,
        old,
        [
            (old + 1, "user", query),
            (
                old + 2,
                "assistant",
                "已实现 CedarLaunch 历史版本的登录界面。",
            ),
            (START + 501, "user", query),
        ],
    );
    cli(&dir, &["build", "--json"]);
    check(&["--since", "2026-01-01"]);
}
