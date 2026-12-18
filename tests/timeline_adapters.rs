use engram::adapters::{iter_sessions_checked, parse_opencode_dir};
use engram::model::{RawSession, Turn};
use serde_json::{json, Value};
use std::fs;
use tempfile::tempdir;

fn parse(agent: &str, name: &str, body: &str) -> RawSession {
    let dir = tempdir().unwrap();
    let path = dir.path().join(name);
    fs::write(&path, body).unwrap();
    let mut sessions = iter_sessions_checked(&path, Some(agent)).unwrap();
    assert_eq!(sessions.len(), 1, "{agent}");
    sessions.pop().unwrap()
}

fn lines(rows: &[Value]) -> String {
    rows.iter().map(|r| format!("{r}\n")).collect()
}

#[test]
fn non_alternating_turns_preserve_source_order_and_only_message_timestamps() {
    let rows = [
        json!({"role":"user","content":"first", "timestamp":1700000000000_i64}),
        json!({"role":"user","content":"correction"}),
        json!({"role":"assistant","content":[{"type":"thinking","text":"hidden"}]}),
        json!({"role":"assistant","content":"result", "timestamp":1700000002}),
        json!({"role":"assistant","content":"follow-up", "timestamp":1700000001}),
    ];
    let body = json!({"history":rows, "startTime":1600000000}).to_string();
    for agent in ["generic", "cline", "continue", "gemini", "qwen"] {
        let s = parse(agent, "chat.json", &body);
        assert_eq!(s.prompts, ["first", "correction"]);
        assert_eq!(s.asst, ["result", "follow-up"]);
        assert_eq!(s.msgs, 4);
        assert_eq!(
            s.timeline,
            [
                Turn::prompt(0, Some(1700000000.0)),
                Turn::prompt(1, None),
                Turn::assistant(0, Some(1700000002.0)),
                Turn::assistant(1, Some(1700000001.0))
            ],
            "{agent}"
        );
    }
    let jsonl = parse("generic", "chat.jsonl", &lines(&rows));
    assert_eq!(
        jsonl.timeline,
        parse("generic", "chat.json", &body).timeline
    );
}

#[test]
fn jsonl_filters_do_not_leave_extra_roles_or_shift_ordinals() {
    let rows = lines(&[
        json!({"type":"user","message":{"content":"ask"},"timestamp":100}),
        json!({"type":"assistant","message":{"content":"hidden"},"isSidechain":true}),
        json!({"type":"assistant","message":{"content":"a"},"timestamp":102}),
        json!({"type":"assistant","message":{"content":"b"},"timestamp":103}),
        json!({"type":"user","message":{"content":"changed"},"timestamp":104}),
    ]);
    let expected = [
        Turn::prompt(0, Some(100.0)),
        Turn::assistant(0, Some(102.0)),
        Turn::assistant(1, Some(103.0)),
        Turn::prompt(1, Some(104.0)),
    ];
    assert_eq!(parse("claude", "chat.jsonl", &rows).timeline, expected);
    let extra = json!({"type":"message","role":"assistant","text":"c","__timestamp":105});
    let wb = parse("workbuddy", "chat.jsonl", &format!("{rows}{extra}\n"));
    assert_eq!(wb.timeline[..4], expected);
    assert_eq!(wb.timeline[4], Turn::assistant(2, Some(105.0)));

    let ag = lines(&[
        json!({"type":"USER_INPUT","created_at":100,"content":"ask"}),
        json!({"type":"USER_INPUT","created_at":101,"content":"ask"}),
        json!({"type":"PLANNER_RESPONSE","created_at":102,"content":"a"}),
        json!({"type":"PLANNER_RESPONSE","created_at":103,"content":"b"}),
        json!({"type":"USER_INPUT","created_at":104,"content":"changed"}),
    ]);
    assert_eq!(parse("antigravity", "chat.jsonl", &ag).timeline, expected);
}

#[test]
fn chatgpt_uses_parent_chain_but_does_not_invent_mapping_order() {
    let mut chat = json!({"current_node":"a","mapping":{
        "z":{"message":{"author":{"role":"user"},"content":{"parts":["ask"]}}},
        "b":{"parent":"z","message":{"author":{"role":"assistant"},"content":{"parts":["discarded branch"]}}},
        "a":{"parent":"z","message":{"author":{"role":"assistant"},"content":{"parts":["selected"]}}}
    }});
    let active = parse("chatgpt", "export.json", &chat.to_string());
    assert_eq!(active.asst, ["selected"]);
    assert_eq!(
        active.timeline,
        [Turn::prompt(0, None), Turn::assistant(0, None)]
    );
    chat["current_node"] = Value::Null;
    let unknown = parse("chatgpt", "export.json", &chat.to_string());
    assert_eq!(unknown.msgs, 3);
    assert!(unknown.timeline.is_empty());

    let web = json!({"chat_messages":[
        {"sender":"assistant","text":"hello","created_at":200},
        {"sender":"human","text":"request","created_at":201}
    ]});
    assert_eq!(
        parse("claude_web", "export.json", &web.to_string()).timeline,
        [
            Turn::assistant(0, Some(200.0)),
            Turn::prompt(0, Some(201.0))
        ]
    );
}

#[test]
fn request_response_pairs_skip_missing_responses() {
    let copilot = json!({"requests":[
        {"message":{"text":"first"},"timestamp":12,
         "response":[{"kind":"thinking","value":"discarded"}]},
        {"message":{"text":"second"},"response":[{"value":"reply"}]}
    ]});
    let s = parse("copilot", "chat.json", &copilot.to_string());
    assert_eq!(
        s.timeline,
        [
            Turn::prompt(0, Some(12.0)),
            Turn::prompt(1, None),
            Turn::assistant(0, None)
        ]
    );
    let aider = "# aider chat started at 2026-12-01 10:20:30\n#### first\n#### /help\nignored\n#### second\nreply\n";
    let s = parse("aider", ".aider.chat.history.md", aider);
    assert_eq!(
        s.timeline,
        [
            Turn::prompt(0, None),
            Turn::prompt(1, None),
            Turn::assistant(0, None)
        ]
    );
}

#[test]
fn opencode_uses_message_time_only_when_order_can_be_resolved() {
    let dir = tempdir().unwrap();
    let chat = dir.path().join("conversation");
    fs::create_dir(&chat).unwrap();
    let write = |file: &str, role: &str, ts: u64| {
        fs::write(
            chat.join(file),
            json!({"role":role,"content":file,"time":{"created":ts}}).to_string(),
        )
        .unwrap();
    };
    write("a.json", "assistant", 2);
    write("b.json", "user", 1);
    let parsed = parse_opencode_dir(dir.path()).unwrap();
    assert_eq!(
        parsed[0].timeline,
        [Turn::prompt(0, Some(1.0)), Turn::assistant(0, Some(2.0))]
    );
    write("c.json", "assistant", 2);
    let unknown = parse_opencode_dir(dir.path()).unwrap();
    assert_eq!(unknown[0].msgs, 3);
    assert!(unknown[0].timeline.is_empty());
}

#[test]
fn dsh_timestamps_are_in_seconds_and_runtime_content_is_not_a_turn() {
    let rows = lines(&[
        json!({"type":"session","version":4,"id":"dshsession","createdAt":1000}),
        json!({"type":"user/message","time":1100,"data":{"source":{"kind":"user"},"content":[{"type":"text","text":"ask"}]}}),
        json!({"type":"user/message","time":1200,"data":{"source":{"kind":"runtime-context"},"content":[{"type":"text","text":"discard"}]}}),
        json!({"type":"assistant/message","time":1300,"data":{"message":{"content":[{"type":"text","text":"reply"}]}}}),
    ]);
    let s = parse("dsh", "session.v4.jsonl", &rows);
    assert_eq!(
        s.timeline,
        [Turn::prompt(0, Some(1.1)), Turn::assistant(0, Some(1.3))]
    );
}
