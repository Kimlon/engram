use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use engram::mcp::{handle_rpc_checked, RpcError};
use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

const QUOTE: &str = "待办数据离线缓存";

struct Archive {
    dir: TempDir,
    cfg: Config,
}

impl Archive {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("sessions");
        fs::create_dir(&src).unwrap();
        for id in ["first", "second", "outside"] {
            let cwd = if id == "outside" {
                "/work/b"
            } else {
                "/work/a"
            };
            let meta = json!({"type":"session_meta","timestamp":1796083200,
                "payload":{"session_id":id,"cwd":cwd}});
            let prompt = json!({"type":"response_item","timestamp":1796083201,
                "payload":{"type":"message","role":"user","content":format!("请为 saffron 实现{QUOTE}。")}});
            let reply = json!({"type":"response_item","timestamp":1796083202,
                "payload":{"type":"message","role":"assistant","phase":"final_answer",
                    "content":format!("indigo 已支持{QUOTE}。")}});
            fs::write(
                src.join(format!("rollout-{id}.jsonl")),
                format!("{meta}\n{prompt}\n{reply}\n"),
            )
            .unwrap();
        }
        let cfg: Config = serde_json::from_value(json!({
            "kb_root":dir.path().join("kb"),"sources_only":true,
            "sources":[{"agent":"codex","root":src}],
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}
        }))
        .unwrap();
        cfg.save(Some(&dir.path().join("config.json"))).unwrap();
        let build = run_build(&cfg, cfg.kb_root.as_ref(), &BuildOptions::default()).unwrap();
        assert_eq!(build.gate.status, "active");
        Self { dir, cfg }
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.dir.path())
            .arg("--config")
            .arg(self.dir.path().join("config.json"))
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.cli(&[args, &["--json"]].concat());
        assert!(out.status.success(), "{args:?} {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn call(&self, name: &str, args: Value) -> Result<Value, RpcError> {
        handle_rpc_checked(
            &self.cfg,
            self.cfg.kb_root.as_ref(),
            "tools/call",
            &json!({"name":name, "arguments":args}),
        )
    }

    fn text(&self, name: &str, args: Value) -> String {
        let out = self.call(name, args).unwrap();
        assert_ne!(out["isError"], true, "{out}");
        out["content"][0]["text"].as_str().unwrap().to_owned()
    }
}

#[test]
fn same_quote_keeps_the_requested_speaker_and_scope_across_pages() {
    let a = Archive::new();
    for (role, marker) in [("prompt", "saffron"), ("assistant", "indigo")] {
        let args = [QUOTE, "--cwd", "/work/a", "--role", role];
        let list = a.json(&[&["search"][..], &args].concat());
        let hits = list["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        for hit in hits {
            assert_eq!(hit["match_field"], role);
            assert!(hit["snippet"].as_str().unwrap().contains(marker));
            assert!(hit["reference"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{role} #")));
        }
        // With no role this topic would be routed to the inbox.
        let answer = a.json(&[&["recall"][..], &args].concat());
        assert_eq!(answer["intent"], "search");
        let request = json!({"query":QUOTE,"cwd":"/work/a","role":role});
        for tool in ["engram_search", "engram_recall"] {
            let text = a.text(tool, request.clone());
            assert_eq!(text, answer["text"], "{tool}");
            assert!(
                text.contains(hits[0]["reference"].as_str().unwrap()),
                "{text}"
            );
            assert!(
                text.contains(&format!("role={role}")) && text.contains(&format!("--role {role}")),
                "{text}"
            );
        }
        let next = a.text(
            "engram_search",
            json!({"query":QUOTE,"cwd":"/work/a","role":role,"offset":1,"limit":4}),
        );
        assert!(
            next.contains(hits[1]["reference"].as_str().unwrap()),
            "{next}"
        );
        assert!(
            !next.contains(hits[0]["canonical_id"].as_str().unwrap())
                && !next.contains("codex:outside"),
            "{next}"
        );
    }
    let preview = a.text("engram_search", json!({"query":QUOTE,"cwd":"/work/a"}));
    assert!(preview.contains("用户和助手均提到"), "{preview}");
}

#[test]
fn missing_role_match_never_returns_the_other_speaker() {
    let a = Archive::new();
    for (role, query) in [("assistant", "saffron"), ("prompt", "indigo")] {
        let hits = a.json(&["search", query, "--role", role]);
        assert_eq!(hits["hits"], json!([]));
        for tool in ["engram_search", "engram_recall"] {
            let text = a.text(tool, json!({"query":query,"cwd":"/work/a","role":role}));
            assert!(
                text.contains("未命中") && !text.contains("codex:"),
                "{text}"
            );
        }
    }
}

#[test]
fn role_requires_a_valid_speaker_and_keyword_search() {
    let a = Archive::new();
    let catalog =
        handle_rpc_checked(&a.cfg, a.cfg.kb_root.as_ref(), "tools/list", &json!({})).unwrap();
    for tool in ["engram_search", "engram_recall"] {
        let schema = &catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == tool)
            .unwrap()["inputSchema"];
        assert_eq!(
            schema["properties"]["role"]["enum"],
            json!(["prompt", "assistant"])
        );
        for role in [
            json!(null),
            json!(false),
            json!(""),
            json!("user"),
            json!("ASSISTANT"),
        ] {
            let args = json!({"cwd":"/work/a","query":QUOTE,"role":role});
            assert_eq!(a.call(tool, args).unwrap_err().code, -32602);
        }
        let empty = json!({"cwd":"/work/a","query":" ","role":"prompt"});
        assert_eq!(a.call(tool, empty).unwrap_err().code, -32602);
    }
    for intent in ["resume", "memory", "inbox", "decisions"] {
        let bad = json!({"cwd":"/work/a","query":QUOTE,"role":"assistant","intent":intent});
        assert_eq!(a.call("engram_recall", bad).unwrap_err().code, -32602);
    }
    for args in [
        &["search", "--role", "prompt"][..],
        &["search", QUOTE, "--role", "user"],
        &["recall", " ", "--role", "assistant"],
        &["recall", QUOTE, "--role", "prompt", "--intent", "memory"],
    ] {
        assert!(!a.cli(args).status.success(), "{args:?}");
    }
}
