use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use engram::extract::est_tokens;
use engram::mcp::{handle_rpc_checked, RpcError};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

const ID: &str = "codex:beacon";
const TOPIC: &str = "AtlasBeacon";
const PROJECT: &str = "/work/beacon";
const LEAD: &str = "最终决定，";

fn prefix() -> String {
    // Both UTF-8 byte offsets and character offsets after lowercasing İ are wrong.
    format!("{}🚀 İ e\u{301} 左侧标识。", "准备记录。".repeat(950))
}

struct Archive {
    dir: TempDir,
    cfg: Config,
}

impl Archive {
    fn new(active: bool) -> Self {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("sessions");
        fs::create_dir(&src).unwrap();
        let cfg: Config = serde_json::from_value(json!({
            "kb_root":dir.path().join("kb"), "sources_only":true,
            "sources":[{"agent":"codex", "root":src}],
            "gate":{"min_sessions":if active {1} else {100},"min_compression":0,"min_payoff":0}
        }))
        .unwrap();
        cfg.save(Some(&dir.path().join("config.json"))).unwrap();
        let archive = Self { dir, cfg };
        archive.rebuild("翠鸟方案");
        archive
    }

    fn rebuild(&self, plan: &str) {
        let body = format!(
            "{}{LEAD}{TOPIC} 采用{plan}。右侧标识。{}",
            prefix(),
            "后续记录。".repeat(900)
        );
        let mut lines = vec![json!({"type":"session_meta","timestamp":1765000000,
            "payload":{"session_id":"beacon","cwd":PROJECT}})
        .to_string()];
        let turns = [
            ("user", "先列出待办。"),
            ("assistant", "第一轮已经结束。"),
            ("user", "核对部署选择，password=SampleKey79!"),
            ("assistant", body.as_str()),
            ("user", "再确认回滚步骤。"),
        ];
        for (i, (role, content)) in turns.into_iter().enumerate() {
            let mut payload = json!({"type":"message","role":role,"content":content});
            if role == "assistant" {
                payload["phase"] = json!("final_answer");
            }
            lines.push(
                json!({"type":"response_item","timestamp":1765000001+i,"payload":payload})
                    .to_string(),
            );
        }
        fs::write(
            self.dir.path().join("sessions/rollout-beacon.jsonl"),
            lines.join("\n") + "\n",
        )
        .unwrap();
        let summary = run_build(
            &self.cfg,
            Path::new(&self.cfg.kb_root),
            &BuildOptions {
                force: true,
                ..BuildOptions::default()
            },
        )
        .unwrap();
        assert_eq!(summary.sessions_total, 1, "{:?}", summary.warnings);
        assert_eq!(
            summary.gate.status,
            if self.cfg.gate.min_sessions == 1 {
                "active"
            } else {
                "dormant"
            }
        );
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.dir.path())
            .args(["--config", "config.json"])
            .args(args)
            .output()
            .unwrap()
    }

    fn cli(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn report(&self, command: &str) -> Value {
        serde_json::from_str(&self.cli(&[command, TOPIC, "--cwd", PROJECT, "--json"])).unwrap()
    }

    fn mcp(&self, args: Value) -> Result<Value, RpcError> {
        handle_rpc_checked(
            &self.cfg,
            Path::new(&self.cfg.kb_root),
            "tools/call",
            &json!({"name":"engram_show","arguments":args}),
        )
    }

    fn show(&self, at: &str, budget: usize) -> String {
        let cli = self.cli(&["show", ID, "--at", at, "--max-tokens", &budget.to_string()]);
        let reply = self
            .mcp(json!({"session_id":ID,"at":at,"max_tokens":budget}))
            .unwrap();
        assert_eq!(reply["isError"], false, "{reply}");
        assert_eq!(
            cli.trim_end(),
            reply["content"][0]["text"].as_str().unwrap().trim_end()
        );
        assert!(est_tokens(cli.trim_end()) <= budget);
        cli
    }
}

#[test]
fn search_and_decision_locations_open_distinct_unicode_offsets_with_context() {
    let a = Archive::new(true);
    let search = a.report("search");
    let decisions = a.report("decisions");
    let event = decisions["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "decision")
        .unwrap();
    let start = prefix().chars().count();
    for (item, field, offset) in [
        (event, "location", start),
        (
            &search["hits"][0],
            "match_location",
            start + LEAD.chars().count(),
        ),
    ] {
        let position = item[field].as_str().unwrap();
        assert_eq!(position, format!("assistant #1 @ char {offset}"));
        let reference = item["reference"].as_str().unwrap();
        let (plain, tag) = reference.split_once('~').unwrap();
        assert_eq!(plain, position);
        assert!(!tag.is_empty());
        let text = a.show(reference, 800);
        for marker in [
            "核对部署选择",
            "左侧标识",
            "AtlasBeacon 采用翠鸟方案",
            "右侧标识",
            "再确认回滚步骤",
        ] {
            assert!(text.contains(marker), "{marker}: {text}");
        }
        assert!(!text.contains("SampleKey79") && !text.contains("未校验"));
        let legacy = a.show(position, 800);
        assert!(
            legacy.contains("未校验") && legacy.contains("翠鸟方案"),
            "{legacy}"
        );
        assert!(a.show(reference, 200).contains(TOPIC));
    }
    let at = event["reference"].as_str().unwrap();
    assert!(a.show("prompt #0 @ char 0", 120).contains("先列出待办"));
    a.show(at, 1);
    let explicit = a.cli(&["show", ID, "--mode", "timeline", "--at", at]);
    let reply = a
        .mcp(json!({"session_id":ID,"mode":"timeline","at":at}))
        .unwrap();
    assert_eq!(
        explicit.trim_end(),
        reply["content"][0]["text"].as_str().unwrap().trim_end()
    );
}

#[test]
fn stale_or_out_of_range_references_do_not_fall_back_to_the_new_transcript() {
    let a = Archive::new(true);
    let before = a.report("search");
    let old = before["hits"][0]["reference"].as_str().unwrap();
    // Preserve ID, role, index, timestamps, character offset and body length.
    a.rebuild("银狐方案");
    let after = a.report("search");
    let new = after["hits"][0]["reference"].as_str().unwrap();
    assert_eq!(
        old.split_once('~').unwrap().0,
        new.split_once('~').unwrap().0
    );
    assert_ne!(old, new);
    assert!(a.show(new, 400).contains("银狐方案"));
    let moved = format!("assistant #1 @ char 0~{}", new.split_once('~').unwrap().1);
    for at in [
        old,
        &moved,
        "assistant #99 @ char 0",
        "assistant #1 @ char 900000",
    ] {
        let out = a.run(&["show", ID, "--at", at]);
        assert!(!out.status.success());
        for bytes in [&out.stdout, &out.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains("银狐方案"));
        }
        let reply = a.mcp(json!({"session_id":ID,"at":at})).unwrap();
        assert_eq!(reply["isError"], true);
        assert!(!reply.to_string().contains("银狐方案"));
    }
}

#[test]
fn invalid_references_and_incompatible_options_are_rejected_before_the_gate() {
    let a = Archive::new(false);
    let valid = "assistant #1 @ char 0";
    assert_eq!(a.run(&["show", ID, "--at", valid]).status.code(), Some(3));
    let reject = |args: &[&str], params: Value| {
        let status = a.run(args).status;
        assert!(!status.success() && status.code() != Some(3), "{args:?}");
        assert_eq!(a.mcp(params).unwrap_err().code, -32602, "{args:?}");
    };
    for at in [
        " ",
        "system #1 @ char 0",
        "assistant #-1 @ char 0",
        "prompt #0 @ char -1",
        "assistant #0 @ char 0~",
        "assistant #0 @ char 0 trailing",
    ] {
        reject(&["show", ID, "--at", at], json!({"session_id":ID,"at":at}));
    }
    for mode in ["summary", "conclusions", "full"] {
        reject(
            &["show", ID, "--at", valid, "--mode", mode],
            json!({"session_id":ID,"at":valid,"mode":mode}),
        );
    }
    reject(
        &["show", ID, "--at", valid, "--query", TOPIC],
        json!({"session_id":ID,"at":valid,"query":TOPIC}),
    );
}

#[test]
fn later_appends_preserve_old_references_and_role_arrays_never_invent_neighbors() {
    let a = Archive::new(true);
    let result = a.report("search");
    let reference = result["hits"][0]["reference"].as_str().unwrap();
    let db =
        rusqlite::Connection::open(Path::new(&a.cfg.kb_root).join("_system/engram.db")).unwrap();
    db.execute("UPDATE source_records SET asst_json=json_insert(asst_json,'$[#]','other task'),
        timeline_json=json_insert(timeline_json,'$[#]',json_object('role','assistant','index',2,'ts',1765000088,'phase','final_answer')) WHERE canonical_id=?1", [ID]).unwrap();
    assert!(a.show(reference, 800).contains("翠鸟方案"));
    db.execute(
        "UPDATE source_records SET timeline_json='[]' WHERE canonical_id=?1",
        [ID],
    )
    .unwrap();
    let text = a.show(reference, 800);
    assert!(text.contains("顺序未知") && text.contains("翠鸟方案"));
    assert!(
        !text.contains("再确认回滚步骤")
            && !text.contains("核对部署选择")
            && !text.contains("other task")
    );
    assert!(a.show(reference, 1).chars().count() <= 3);
}
