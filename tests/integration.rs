use engram::adapters;
use engram::builder::{self, BuildOptions};
use engram::config::{Config, GateConfig, SourceConfig};
use engram::db::Database;
use engram::extract::{est_tokens, extract_artifacts, extract_conclusions};
use engram::recall::{
    self, check_gate, check_gate_with_auto_wake, load_gate, read_topic_page, show_session,
    show_session_with_query, GateCheck, SearchOptions,
};
use engram::redact::Redactor;
use engram::tokenizer::Tokenizer;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn redaction_covers_all_secrets_json_kv_slash_creds_without_path_false_positives() {
    let sample = r#"---
title: sk-notification setup
status: active
source_sessions: 12
---

OpenAI key: sk-proj-abc1234567890xyz
Anthropic key: sk-ant-api03-1234567890abcdef
GitHub: ghp_1234567890abcdefghij1234567890
AWS: AKIAIOSFODNN7EXAMPLE
Google: AIzaSyD1234567890abcdefghijklmno
DB: postgres://admin:Sup3rS3cret!@db.internal:5432/prod
JWT: eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c
Bearer: Bearer AbCdEfGhIjKlMnOpQrStUvWxYz1234
JSON KV: {"api_key": "MyJsonSecret99!", "password": "JsonPass!2026"}
Slash cred: admin/P@ss2026
CN: 密码是 MyP@ss2026，手机号 13812345678
Safe path: /home/user/project and /Users/admin/workspace
Safe identifier: sk-notification and IP 192.168.1.100
-----BEGIN RSA PRIVATE KEY-----
MIIEpAIBAAKCAQEA1234567890
-----END RSA PRIVATE KEY-----
Bare repeat later: MyP@ss2026 and MyJsonSecret99!
"#;

    // Diagnostics before redaction must NEVER echo raw secret values or URI usernames
    let pre_scan = Redactor::scan(sample);
    assert!(!pre_scan.is_empty());
    let pre_joined = pre_scan.join(",");
    assert!(!pre_joined.contains("admin"));
    assert!(!pre_joined.contains("sk-proj"));
    assert!(!pre_joined.contains("Sup3r"));

    let mut r = Redactor::new();
    r.collect(sample);
    r.finalize();
    let cleaned = r.redact_page(sample);

    // YAML keys untouched
    assert!(cleaned.contains("title: sk-notification setup"));
    assert!(cleaned.contains("status: active"));

    // All secrets purged
    for secret in [
        "sk-proj-abc1234567890xyz",
        "sk-ant-api03-1234567890abcdef",
        "ghp_1234567890abcdefghij1234567890",
        "AKIAIOSFODNN7EXAMPLE",
        "AIzaSyD1234567890abcdefghijklmno",
        "Sup3rS3cret!",
        "eyJhbGciOiJIUzI1NiJ9",
        "AbCdEfGhIjKlMnOpQrStUvWxYz1234",
        "MyJsonSecret99!",
        "JsonPass!2026",
        "P@ss2026",
        "MyP@ss2026",
        "13812345678",
        "MIIEpAIBAAKCAQEA1234567890",
    ] {
        assert!(!cleaned.contains(secret), "secret leaked: {secret}");
    }
    assert!(cleaned.contains("138****5678"));
    assert!(cleaned.contains("[REDACTED PRIVATE KEY]"));

    // Safe paths & identifiers preserved (NO false positive on /home/user/project!)
    assert!(cleaned.contains("/home/user/project"));
    assert!(cleaned.contains("/Users/admin/workspace"));
    assert!(cleaned.contains("sk-notification"));
    assert!(cleaned.contains("192.168.1.100"));

    // Post-redaction unified scan finds ZERO leaks
    let leaks = Redactor::scan(&cleaned);
    assert!(leaks.is_empty(), "expected 0 leaks, got: {leaks:?}");
}

#[test]
fn tokenizer_preserves_lowercase_splits_camelcase_and_prioritizes_custom_synonyms() {
    let custom_syns = vec![vec!["登录态".to_string(), "mycustomtoken".to_string()]];
    let tok = Tokenizer::new(&["EngramCore".to_string()], &custom_syns);

    let terms = tok.extract_topic_terms("使用 docker 和 redis 配合 sqlite fts5 做 rust 服务");
    let lower_keys: Vec<String> = terms.keys().map(|k| k.to_lowercase()).collect();
    for expected in ["docker", "redis", "sqlite", "fts5", "rust"] {
        assert!(
            lower_keys.contains(&expected.to_string()),
            "missing lowercase tech term `{expected}` in {lower_keys:?}"
        );
    }

    let parts = Tokenizer::split_identifier("UserAuthMiddleware");
    assert!(parts.contains(&"userauthmiddleware".to_string()));
    assert!(parts.contains(&"auth".to_string()));
    assert!(parts.contains(&"middleware".to_string()));

    // `sqlite` must NOT falsely expand to `postgres` or `mysql`
    let sqlite_syns = tok.synonyms_of("sqlite");
    assert!(!sqlite_syns.contains(&"postgres".to_string()));
    assert!(!sqlite_syns.contains(&"mysql".to_string()));

    // Custom synonyms MUST appear before built-in truncation
    let q = tok.expand_query("登录态");
    assert!(
        q.synonym_terms.contains(&"mycustomtoken".to_string()),
        "custom synonym missing: {:?}",
        q.synonym_terms
    );
    assert!(
        q.synonym_terms.iter().any(|s| s == "鉴权" || s == "jwt"),
        "built-in auth synonyms missing: {:?}",
        q.synonym_terms
    );
}

#[test]
fn bilingual_extractor_rejects_chinese_and_english_questions_and_captures_spaced_paths() {
    let prompts = vec![
        "Inspect \"/Users/dev/Library/Application Support/Code/User/settings.json\" and \"C:\\Program Files\\MyApp\\config.toml\"".to_string(),
    ];
    let asst = vec![
        "Root cause: SQLITE_BUSY occurred because WAL mode was disabled on the connection pool.\n\
         Decision: Switched to rusqlite with WAL mode and batch transactions.\n\
         最终结论是不是应该改用异步刷新呢？\n\
         根因难道是因为锁冲突吗？\n\
         踩坑注意：不要在多线程里共享未加锁的临时文件句柄。\n\
         Would you like me to also write a migration script?\n\
         要不要我顺便帮你把文档也改一下？\n\
         cargo test --release\n\
         Updated rusqlite v0.32.1 in src/db.rs."
            .to_string(),
    ];

    let concls = extract_conclusions(&asst, 10);
    assert!(concls
        .iter()
        .any(|c| c.kind == "fix" && c.text.contains("SQLITE_BUSY")));
    assert!(concls
        .iter()
        .any(|c| c.kind == "decision" && c.text.contains("Switched to rusqlite")));
    assert!(concls
        .iter()
        .any(|c| c.kind == "pitfall" && c.text.contains("踩坑注意")));

    // Chinese AND English questions + offers MUST be excluded!
    assert!(
        !concls.iter().any(|c| c.text.contains("是不是应该改用")),
        "Chinese question leaked into conclusions: {concls:?}"
    );
    assert!(
        !concls.iter().any(|c| c.text.contains("难道是因为锁冲突")),
        "Chinese question leaked into conclusions: {concls:?}"
    );
    assert!(!concls.iter().any(|c| c.text.contains("Would you like")));
    assert!(!concls.iter().any(|c| c.text.contains("要不要我")));

    // Quoted paths containing spaces must stay intact!
    let arts = extract_artifacts(&prompts, &asst, 14);
    assert!(
        arts.iter().any(|a| a.kind == "path"
            && a.value == "/Users/dev/Library/Application Support/Code/User/settings.json"),
        "spaced macOS path truncated: {arts:?}"
    );
    assert!(
        arts.iter()
            .any(|a| a.kind == "path" && a.value == "C:\\Program Files\\MyApp\\config.toml"),
        "spaced Windows path truncated: {arts:?}"
    );
    assert!(arts
        .iter()
        .any(|a| a.kind == "path" && a.value == "src/db.rs"));
    assert!(arts
        .iter()
        .any(|a| a.kind == "cmd" && a.value.contains("cargo test --release")));
    assert!(arts
        .iter()
        .any(|a| a.kind == "version" && a.value.contains("0.32.1")));
    assert!(arts
        .iter()
        .any(|a| a.kind == "error" && a.value.contains("SQLITE_BUSY")));
}

#[test]
fn adapters_utf8_md_safe_chatgpt_active_branch_codex_dedup_and_aider_unique_ids() {
    let dir = TempDir::new().unwrap();

    // 1. Chinese/Emoji Markdown whose 400th byte lands mid-character MUST NOT panic in sniff()!
    let cn_md = dir.path().join("notes.md");
    let mut text = "a".repeat(399);
    text.push_str("中文测试🔥🚀不会触发字节边界恐慌");
    fs::write(&cn_md, &text).unwrap();
    assert_eq!(adapters::sniff(&cn_md), "generic");
    assert!(adapters::iter_sessions_checked(&cn_md, None)
        .unwrap()
        .is_empty());

    // 2. ChatGPT export with discarded branch: ONLY `current_node` chain should be extracted!
    let cg_path = dir.path().join("conversations.json");
    fs::write(
        &cg_path,
        json!([{
            "id": "cg-branch",
            "title": "Active Branch Test",
            "current_node": "n_good",
            "mapping": {
                "root": {"id": "root", "parent": null},
                "u1": {"id": "u1", "parent": "root", "message": {"author": {"role": "user"}, "create_time": 100.0, "content": {"parts": ["Which DB?"]}}},
                "n_discarded": {"id": "n_discarded", "parent": "u1", "message": {"author": {"role": "assistant"}, "create_time": 110.0, "content": {"parts": ["DISCARDED_BAD_ANSWER"]}}},
                "n_good": {"id": "n_good", "parent": "u1", "message": {"author": {"role": "assistant"}, "create_time": 120.0, "content": {"parts": ["ACTIVE_GOOD_ANSWER"]}}}
            }
        }])
        .to_string(),
    )
    .unwrap();
    let cg = adapters::iter_sessions_checked(&cg_path, Some("chatgpt")).unwrap();
    assert_eq!(cg.len(), 1);
    assert_eq!(cg[0].asst, vec!["ACTIVE_GOOD_ANSWER"]);
    assert!(!cg[0].asst.join("\n").contains("DISCARDED_BAD_ANSWER"));

    // 3. Codex JSONL dual user_message + response_item(user) must NOT double-count!
    let codex_path = dir
        .path()
        .join("rollout-00000000-0000-0000-0000-000000000001.jsonl");
    fs::write(
        &codex_path,
        format!(
            "{}\n{}\n{}\n{}\n",
            json!({"type":"session_meta","timestamp":1765000000,"payload":{"session_id":"cx-1","cwd":"/repo/x"}}),
            json!({"type":"event_msg","timestamp":1765000001,"payload":{"type":"user_message","message":"Fix FTS5 rowid"}}),
            json!({"type":"response_item","timestamp":1765000001,"payload":{"type":"message","role":"user","content":"Fix FTS5 rowid"}}),
            json!({"type":"response_item","timestamp":1765000005,"payload":{"type":"message","role":"assistant","content":"Done."}})
        ),
    )
    .unwrap();
    let cx = adapters::iter_sessions_checked(&codex_path, Some("codex")).unwrap();
    assert_eq!(cx.len(), 1);
    assert_eq!(cx[0].prompts.len(), 1);
    assert_eq!(cx[0].msgs, 2);

    // 4. Two `.aider.chat.history.md` files in different projects MUST have distinct stable IDs!
    let p1 = dir.path().join("proj-a");
    let p2 = dir.path().join("proj-b");
    fs::create_dir_all(&p1).unwrap();
    fs::create_dir_all(&p2).unwrap();
    let a1 = p1.join(".aider.chat.history.md");
    let a2 = p2.join(".aider.chat.history.md");
    fs::write(
        &a1,
        "# aider chat started at 2026-12-01\n#### Task A\nResult A\n",
    )
    .unwrap();
    fs::write(
        &a2,
        "# aider chat started at 2026-12-01\n#### Task B\nResult B\n",
    )
    .unwrap();
    let s1 = adapters::iter_sessions_checked(&a1, Some("aider")).unwrap();
    let s2 = adapters::iter_sessions_checked(&a2, Some("aider")).unwrap();
    assert_ne!(
        s1[0].id, s2[0].id,
        "different aider repos must not collide on ID"
    );

    // 5. Antigravity
    let agy_dir = dir
        .path()
        .join("brain")
        .join("conv-agy-1")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&agy_dir).unwrap();
    let agy_p = agy_dir.join("transcript.jsonl");
    fs::write(
        &agy_p,
        format!(
            "{}\n{}\n",
            json!({"step_index":0,"type":"USER_INPUT","created_at":"2026-12-10T01:00:00Z","content":"<USER_REQUEST>\nHello Agy\n</USER_REQUEST>"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-10T01:00:05Z","content":"结论：一切正常。"})
        ),
    )
    .unwrap();
    let agy = adapters::iter_sessions_checked(&agy_p, Some("antigravity")).unwrap();
    assert_eq!(agy[0].id, "conv-agy-1");
    assert_eq!(agy[0].agent, "antigravity");
}

fn write_codex_jsonl(path: &Path, sid: &str, cwd: &str, ts: i64, turns: &[(&str, &str)]) {
    let mut lines = vec![json!({
        "type": "session_meta",
        "timestamp": ts,
        "payload": { "session_id": sid, "cwd": cwd }
    })
    .to_string()];
    for (idx, (u, a)) in turns.iter().enumerate() {
        lines.push(
            json!({
                "type": "response_item",
                "timestamp": ts + (idx as i64) * 10 + 1,
                "payload": { "type": "message", "role": "user", "content": u }
            })
            .to_string(),
        );
        lines.push(
            json!({
                "type": "response_item",
                "timestamp": ts + (idx as i64) * 10 + 5,
                "payload": { "type": "message", "role": "assistant", "content": a }
            })
            .to_string(),
        );
    }
    fs::write(path, lines.join("\n") + "\n").unwrap();
}

fn write_codex_sqlite(codex_root: &Path, tid: &str, title: &str, cwd: &str, msgs: &[(&str, &str)]) {
    fs::create_dir_all(codex_root.join("sqlite")).unwrap();
    let cat_db = codex_root.join("sqlite").join("codex.db");
    {
        let con = Connection::open(&cat_db).unwrap();
        con.execute(
            "CREATE TABLE IF NOT EXISTS local_thread_catalog (thread_id TEXT PRIMARY KEY, display_title TEXT, cwd TEXT)",
            [],
        )
        .unwrap();
        con.execute(
            "INSERT OR REPLACE INTO local_thread_catalog VALUES (?1, ?2, ?3)",
            rusqlite::params![tid, title, cwd],
        )
        .unwrap();
    }
    let th_db = codex_root.join("thread_history_1.sqlite");
    {
        let con = Connection::open(&th_db).unwrap();
        con.execute(
            "CREATE TABLE IF NOT EXISTS thread_items (thread_id TEXT, item_type TEXT, created_at_ms INTEGER, rollout_ordinal INTEGER, item_json TEXT)",
            [],
        )
        .unwrap();
        con.execute(
            "DELETE FROM thread_items WHERE thread_id = ?1",
            rusqlite::params![tid],
        )
        .unwrap();
        for (i, (itype, text)) in msgs.iter().enumerate() {
            let blob = json!({ "content": text }).to_string();
            con.execute(
                "INSERT INTO thread_items VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    tid,
                    itype,
                    1_765_000_000_000i64 + (i as i64) * 1000,
                    i as i64,
                    blob
                ],
            )
            .unwrap();
        }
    }
}

#[test]
fn incremental_equals_full_with_deletions_multisource_winner_and_unmanaged_wiki_preserved() {
    let dir = TempDir::new().unwrap();
    let codex_root = dir.path().join("codex_home");
    let sessions_dir = codex_root.join("sessions");
    let kb_inc = dir.path().join("kb_inc");
    let kb_full = dir.path().join("kb_full");
    fs::create_dir_all(&sessions_dir).unwrap();

    // Shared Codex session `shared-1`: rich 4-msg JSONL + shorter 1-msg SQLite with real title
    let shared_jsonl = sessions_dir.join("rollout-shared-1.jsonl");
    write_codex_jsonl(
        &shared_jsonl,
        "shared-1",
        "/repo/rust-fts",
        1_765_000_000,
        &[
            (
                "配置 rust sqlite fts5",
                "结论：开启 WAL 模式并按 rowid 同步。",
            ),
            ("补充基准测试", "实测延迟降到 2ms。UNIQUE_JSONL_ONLY_MARKER"),
        ],
    );
    write_codex_sqlite(
        &codex_root,
        "shared-1",
        "Rust SQLite 真实标题",
        "/repo/rust-fts",
        &[("userMessage", "配置 rust sqlite fts5")],
    );

    // Extra session to be deleted later
    let doomed_jsonl = sessions_dir.join("rollout-doomed-1.jsonl");
    write_codex_jsonl(
        &doomed_jsonl,
        "doomed-1",
        "/repo/old",
        1_765_010_000,
        &[("临时任务 DOOMED_TOKEN_XYZ", "结论：这条记录之后会被删除。")],
    );

    let make_cfg = |kb: &Path| Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![
            SourceConfig {
                agent: "codex".to_string(),
                root: sessions_dir.to_string_lossy().to_string(),
            },
            SourceConfig {
                agent: "codex".to_string(),
                root: codex_root
                    .join("thread_history_1.sqlite")
                    .to_string_lossy()
                    .to_string(),
            },
        ],
        sources_only: true,
        gate: GateConfig {
            min_sessions: 1,
            min_compression: 0.1,
            min_payoff: 0.0,
            overhead_tokens: 900,
        },
        ..Config::default()
    };

    let cfg_inc = make_cfg(&kb_inc);
    let b1 = builder::run_build(
        &cfg_inc,
        &kb_inc,
        &BuildOptions {
            force: false,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(b1.sessions_total, 2);

    // Place an unmanaged user file inside wiki/ -> build MUST preserve it!
    let user_note = kb_inc.join("wiki").join("user-manual-note.md");
    fs::write(&user_note, "# My personal note\n").unwrap();

    // Update ONLY Codex SQLite (still shorter: 2 msgs < JSONL's 4 msgs) while JSONL stays cached!
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_codex_sqlite(
        &codex_root,
        "shared-1",
        "Rust SQLite 更新标题",
        "/repo/rust-fts",
        &[
            ("userMessage", "配置 rust sqlite fts5"),
            ("agentMessage", "简短实时记录"),
        ],
    );
    // Delete `doomed-1` source file!
    fs::remove_file(&doomed_jsonl).unwrap();

    let b2 = builder::run_build(
        &cfg_inc,
        &kb_inc,
        &BuildOptions {
            force: false,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        b2.sessions_deleted, 1,
        "deleted source must remove orphaned session"
    );
    assert_eq!(b2.sessions_total, 1);
    assert!(user_note.exists(), "unmanaged wiki file must NOT be wiped");

    // Verify doomed session is completely gone from FTS5 search!
    let (doomed_hits, _, _) = recall::run_search(
        &cfg_inc,
        &kb_inc,
        &SearchOptions {
            query: "DOOMED_TOKEN_XYZ".to_string(),
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert!(
        doomed_hits.is_empty(),
        "deleted session must not be recallable"
    );

    // Verify incremental build matches clean full build 100%!
    let cfg_full = make_cfg(&kb_full);
    builder::run_build(
        &cfg_full,
        &kb_full,
        &BuildOptions {
            force: true,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();

    let db_inc = Database::open_readonly(&kb_inc).unwrap();
    let db_full = Database::open_readonly(&kb_full).unwrap();
    let s_inc = db_inc
        .get_session_by_id_or_prefix("shared-1")
        .unwrap()
        .unwrap();
    let s_full = db_full
        .get_session_by_id_or_prefix("shared-1")
        .unwrap()
        .unwrap();

    assert_eq!(s_inc.title, "Rust SQLite 更新标题");
    assert_eq!(s_inc.title, s_full.title);
    assert_eq!(
        s_inc.msgs, 4,
        "richer JSONL copy must NOT be overwritten by shorter SQLite copy"
    );
    assert_eq!(s_inc.msgs, s_full.msgs);
    assert_eq!(s_inc.content_hash, s_full.content_hash);

    // Rich JSONL body marker must still be searchable!
    let (rich_hits, _, _) = recall::run_search(
        &cfg_inc,
        &kb_inc,
        &SearchOptions {
            query: "UNIQUE_JSONL_ONLY_MARKER".to_string(),
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert_eq!(rich_hits.len(), 1);
}

#[test]
fn adjacent_values_share_one_boundary_for_redaction_collection_and_lint() {
    for (category, values) in [
        (
            "api_key_aws",
            (1..=4).map(|i| format!("AKIA{i:016}")).collect::<Vec<_>>(),
        ),
        (
            "api_key_telegram",
            (1..=4)
                .map(|i| format!("9000000{i}:{}", "X".repeat(30)))
                .collect(),
        ),
        (
            "cn_phone",
            (1..=4).map(|i| format!("1380000000{i}")).collect(),
        ),
    ] {
        for sep in [",", " ", "\n", "，", "🦀", ", "] {
            let original = values.join(sep);
            let expected = if category == "cn_phone" {
                (1..=4)
                    .map(|i| format!("138****000{i}"))
                    .collect::<Vec<_>>()
                    .join(sep)
            } else {
                ["***"; 4].join(sep)
            };
            assert_eq!(Redactor::scan(&original), [format!("{category}×4")]);
            assert_eq!(Redactor::redact_inplace(&original), expected);
            assert_eq!(Redactor::redact_inplace(&expected), expected);
            let mut r = Redactor::new();
            r.collect(&original);
            r.finalize();
            if category != "cn_phone" {
                assert_eq!(r.secret_count(), 4);
                for value in &values {
                    assert_eq!(r.redact(&format!("x{value}")), "x***");
                }
            }
            assert!(r.scan_with_collected(&expected).is_empty());
        }
    }
    // Preserve the exact identifier boundaries, including Unicode phone digits.
    for text in [
        "a13800000000",
        "13800000000_",
        "AKIA0000000000000000Z",
        "xASIA0000000000000000",
    ] {
        assert_eq!(Redactor::redact_inplace(text), text);
        assert!(Redactor::scan(text).is_empty());
    }
    assert_eq!(
        Redactor::redact_inplace("13١٢٣٤٥٦٧٨٩，13١٢٣٤٥٦٧٨٩"),
        "13١****٦٧٨٩，13١****٦٧٨٩"
    );
}

#[test]
fn adjacent_values_are_hidden_in_new_and_legacy_search_results() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let kb = dir.path().join("kb");
    let log = dir.path().join("rollout-adjacent.jsonl");
    let cfg = Config {
        kb_root: kb.to_string_lossy().into_owned(),
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: log.to_string_lossy().into_owned(),
        }],
        gate: GateConfig {
            min_sessions: 1,
            min_compression: 0.,
            min_payoff: 0.,
            ..Default::default()
        },
        ..Default::default()
    };
    let config = dir.path().join("config.json");
    cfg.save(Some(&config))?;
    let first = format!("AKIA{:016}", 1);
    let second = format!("ASIA{:016}", 2);
    let reply = format!("最终决定，采用 {first},{second} 作为演示数据。");
    write_codex_jsonl(
        &log,
        "adjacent",
        "/demo",
        1765000000,
        &[("演示数据", &reply)],
    );
    let opts = BuildOptions::default();
    let search = || -> anyhow::Result<()> {
        for query in ["", "演示数据"] {
            let out = Command::new(env!("CARGO_BIN_EXE_engram"))
                .env("HOME", dir.path())
                .arg("--config")
                .arg(&config)
                .args(["search", query, "--json"])
                .output()?;
            assert!(out.status.success());
            let value: Value = serde_json::from_slice(&out.stdout)?;
            let text = value["hits"][0]["conclusions"][0]["text"].as_str().unwrap();
            assert!(text.contains("***,***"));
            assert!(!value.to_string().contains(&second));
        }
        Ok(())
    };
    assert_eq!(builder::run_build(&cfg, &kb, &opts)?.sessions_total, 1);
    search()?;
    assert_eq!(builder::run_lint(&kb)?.leak_count, 0);

    // A v4 record has already masked the first value. Readers must protect the
    // public result before the first refresh, which must also repair storage.
    {
        let db = Database::open(&kb)?;
        let old = reply.replace(&first, "***");
        db.conn
            .execute("UPDATE source_records SET asst_json=json_array(?1)", [&old])?;
        db.conn.execute(
            "UPDATE sessions SET conclusions_json=json_set(conclusions_json,'$[0].text',?1)",
            [&old],
        )?;
        db.set_meta("redact_rules_version", "4")?;
    }
    assert!(builder::run_lint(&kb)?.leak_count >= 2);
    search()?;
    let repaired = builder::run_build(&cfg, &kb, &opts)?;
    assert_eq!(repaired.sessions_upserted, 1);
    assert_eq!(builder::run_lint(&kb)?.leak_count, 0);
    search()?;
    assert_eq!(builder::run_build(&cfg, &kb, &opts)?.sessions_upserted, 0);
    assert_eq!(builder::run_lint(&kb)?.leak_count, 0);
    Ok(())
}

#[test]
fn cross_batch_global_redaction_and_cwd_redaction_audited_by_lint() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();

    // Batch 1: bare secret value + secret inside cwd
    write_codex_jsonl(
        &src.join("rollout-b1.jsonl"),
        "b1",
        "/Users/dev/password=CwdSecret88!",
        1_765_000_000,
        &[(
            "之前用到裸值 CrossBatch99! 来登录",
            "结论：记录了 CrossBatch99! 的用途。",
        )],
    );

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: false,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();

    // Batch 2: introduces strong context `password=CrossBatch99!` in a NEW file
    write_codex_jsonl(
        &src.join("rollout-b2.jsonl"),
        "b2",
        "/Users/dev/app",
        1_765_005_000,
        &[("新服务配置 password=CrossBatch99!", "结论：已配置完成。")],
    );
    builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: false,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();

    // Batch 1 in DB, FTS, and raw snapshot MUST now have CrossBatch99! AND CwdSecret88! scrubbed!
    let db = Database::open_readonly(&kb).unwrap();
    let b1 = db.get_session_by_id_or_prefix("b1").unwrap().unwrap();
    assert!(
        !b1.cwd.contains("CwdSecret88!"),
        "cwd was not redacted: {}",
        b1.cwd
    );
    assert!(!b1.prompts.join("\n").contains("CrossBatch99!"));
    assert!(!b1
        .conclusions
        .iter()
        .map(|c| c.text.as_str())
        .collect::<String>()
        .contains("CrossBatch99!"));

    let raw_text = fs::read_to_string(kb.join(&b1.raw_md_path)).unwrap();
    assert!(!raw_text.contains("CrossBatch99!"));
    assert!(!raw_text.contains("CwdSecret88!"));

    // Searching for the secret in FTS5 must return 0 hits!
    let (leak_hits, _, _) = recall::run_search(
        &cfg,
        &kb,
        &SearchOptions {
            query: "CrossBatch99".to_string(),
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert!(
        leak_hits.is_empty(),
        "redacted secret still searchable in FTS5!"
    );

    // Comprehensive lint (files + DB + FTS) must pass with 0 leaks & 0 IO errors
    let lint = builder::run_lint(&kb).unwrap();
    assert!(lint.db_rows_checked >= 4);
    assert_eq!(lint.leak_count, 0, "leaks: {:?}", lint.issues);
    assert_eq!(lint.io_errors, 0);
    assert_eq!(lint.structural_errors, 0);
}

#[test]
fn filter_before_limit_121_rows_bm25_no_flattening_and_strict_since() {
    let dir = TempDir::new().unwrap();
    let codex_dir = dir.path().join("codex");
    let claude_dir = dir.path().join("claude");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::create_dir_all(&claude_dir).unwrap();

    // 125 short Codex sessions all matching "sqlite" (high BM25 density)
    for i in 0..125 {
        write_codex_jsonl(
            &codex_dir.join(format!("rollout-o{i:03}.jsonl")),
            &format!("o{i:03}"),
            "/repo/other",
            1_765_000_000 + (i as i64) * 60,
            &[("sqlite", "sqlite ok")],
        );
    }

    // 1 long Claude session matching "sqlite" (would rank #126 globally, AFTER a global LIMIT 120!)
    let long_pad = "unrelated filler paragraph about architecture and metrics.\n".repeat(40);
    fs::write(
        claude_dir.join("target-claude.jsonl"),
        format!(
            "{}\n{}\n",
            json!({"type":"user","sessionId":"cl-target","cwd":"/repo/target","timestamp":"2026-12-09T10:00:00Z","message":{"role":"user","content":format!("{long_pad}sqlite optimization target")}}),
            json!({"type":"assistant","sessionId":"cl-target","timestamp":"2026-12-09T10:01:00Z","message":{"role":"assistant","content":"Decision: Tuned sqlite WAL."}})
        ),
    )
    .unwrap();

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![
            SourceConfig {
                agent: "codex".to_string(),
                root: codex_dir.to_string_lossy().to_string(),
            },
            SourceConfig {
                agent: "claude".to_string(),
                root: claude_dir.to_string_lossy().to_string(),
            },
        ],
        sources_only: true,
        ..Config::default()
    };
    builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: true,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();

    // Filtered query MUST find the sole Claude hit even though 125 Codex docs outrank it globally!
    let (hits, _, _) = recall::run_search(
        &cfg,
        &kb,
        &SearchOptions {
            query: "sqlite".to_string(),
            agent: Some("claude".to_string()),
            limit: 5,
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert_eq!(
        hits.len(),
        1,
        "filter-before-LIMIT must return the sole Claude match"
    );
    assert_eq!(hits[0].id, "cl-target");
    assert_eq!(hits[0].tier, 3);
    assert!(hits[0].bm25 > 0.0);

    // Invalid `since` must error explicitly
    let bad_since = recall::run_search(
        &cfg,
        &kb,
        &SearchOptions {
            query: "sqlite".to_string(),
            since: Some("yesterday-ish".to_string()),
            force_gate: true,
            ..SearchOptions::default()
        },
    );
    assert!(bad_since.is_err(), "invalid `since` must fail explicitly");
}

#[test]
fn explicit_missing_config_fails_instead_of_silently_widening_scope() {
    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("does-not-exist.json");
    assert!(Config::load(Some(&missing)).is_err());
    assert!(Config::load_with_mode(Some(&missing), true).is_ok());
}

#[test]
fn mcp_real_subprocess_stdio_protocol_and_tool_discovery() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    let cfg_path = dir.path().join("config.json");
    fs::create_dir_all(&src).unwrap();

    for i in 0..12 {
        let pad = "详细的 rust sqlite 鉴权与性能优化上下文记录与对比数据。\n".repeat(60);
        write_codex_jsonl(
            &src.join(format!("rollout-m{i:02}.jsonl")),
            &format!("m{i:02}"),
            "/workspace/engram-core",
            1_765_000_000 + (i as i64) * 3600,
            &[(
                "优化 rust sqlite 鉴权 JWT 检索",
                &format!("{pad}最终决定：采用 rust + sqlite WAL 提升检索速度。"),
            )],
        );
    }

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        gate: GateConfig {
            min_sessions: 5,
            min_compression: 1.5,
            min_payoff: 0.3,
            overhead_tokens: 900,
        },
        ..Config::default()
    };
    cfg.save(Some(&cfg_path)).unwrap();
    let b = builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: true,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(b.gate.status, "active");
    assert!(matches!(check_gate(&kb, false), GateCheck::Allowed));
    assert!(show_session(&kb, "m01", "conclusions", 300)
        .unwrap()
        .is_some());
    assert!(read_topic_page(&kb, "rust", None, false, 1000)
        .unwrap()
        .is_some());

    // Spawn real `engram` binary over stdio!
    let bin = env!("CARGO_BIN_EXE_engram");
    let mut child = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--kb",
            kb.to_str().unwrap(),
            "mcp",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn engram mcp");

    let requests = [
        "{not valid json".to_string(),
        json!({"id": 99, "method": "ping"}).to_string(),
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}).to_string(),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
        json!({"jsonrpc":"2.0","id":2,"method":"no/such/method"}).to_string(),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}).to_string(),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"engram_search","arguments":{}}}).to_string(),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"engram_search","arguments":{"query":"rust","since":"bad"}}}).to_string(),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"engram_status","arguments":{}}}).to_string(),
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"engram_refresh","arguments":{}}}).to_string(),
        json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"engram_search","arguments":{"query":"登录态","limit":3}}}).to_string(),
        json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"engram_show","arguments":{"session_id":"m01","mode":"full","max_tokens":100}}}).to_string(),
        json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"engram_read_topic","arguments":{"topic":"rust","max_tokens":300}}}).to_string(),
        json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"engram_related","arguments":{"entity":"rust","limit":5}}}).to_string(),
        json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"engram_show","arguments":{"session_id":"m01","max_tokens":0}}}).to_string(),
    ];

    {
        let mut stdin = child.stdin.take().unwrap();
        for r in &requests {
            writeln!(stdin, "{r}").unwrap();
        }
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "mcp stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout_str = String::from_utf8(output.stdout).unwrap();
    let resps: Vec<Value> = stdout_str
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    assert_eq!(
        resps.len(),
        14,
        "expected 14 JSON-RPC responses, got {}",
        resps.len()
    );
    assert_eq!(resps[0]["error"]["code"], -32700);
    assert_eq!(resps[1]["error"]["code"], -32600);
    assert_eq!(resps[2]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(resps[3]["error"]["code"], -32601);
    let tools = resps[4]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 10);
    assert!(tools.iter().any(|t| t["name"] == "engram_recall"));
    assert!(tools.iter().any(|t| t["name"] == "engram_decisions"));
    assert!(tools.iter().any(|t| t["name"] == "engram_inbox"));
    assert_eq!(resps[5]["error"]["code"], -32602);
    assert_eq!(resps[6]["error"]["code"], -32602);

    for r in &resps[7..13] {
        assert_eq!(r["result"]["isError"], false, "tool failed: {r}");
    }
    assert_eq!(resps[13]["error"]["code"], -32602);
    assert!(resps[7]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("\"stats\""));
    assert!(resps[9]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("命中"));

    let shown_txt = resps[10]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        est_tokens(shown_txt) <= 100,
        "MCP show max_tokens=100 must be strictly <= 100, got {} tokens",
        est_tokens(shown_txt)
    );

    let topic_txt = resps[11]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        est_tokens(topic_txt) <= 300,
        "MCP read_topic must be strictly <= 300, got {}",
        est_tokens(topic_txt)
    );

    assert!(resps[12]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("sqlite"));
}

#[test]
fn same_name_unmanaged_wiki_file_is_never_overwritten() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(kb.join("wiki")).unwrap();

    // User already wrote a hand-maintained `wiki/rust.md`!
    let hand_file = kb.join("wiki").join("rust.md");
    fs::write(&hand_file, "# Hand-written Rust Notes\nDO NOT OVERWRITE\n").unwrap();

    for i in 0..4 {
        write_codex_jsonl(
            &src.join(format!("rollout-r{i}.jsonl")),
            &format!("r{i}"),
            "/repo/rust",
            1_765_000_000 + (i as i64) * 100,
            &[("优化 rust 编译速度", "结论：使用 lto=thin。")],
        );
    }

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: true,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(
        fs::read_to_string(&hand_file).unwrap(),
        "# Hand-written Rust Notes\nDO NOT OVERWRITE\n",
        "generated topic page overwrote user's unmanaged wiki/rust.md!"
    );
    assert!(
        kb.join("wiki").join("rust-2.md").exists(),
        "expected generated topic to spill to wiki/rust-2.md"
    );
}

#[test]
fn jsonl_escaped_quote_cross_batch_secret_and_source_records_lint() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();

    // Batch 1: bare value `EscSecret77!`
    write_codex_jsonl(
        &src.join("rollout-e1.jsonl"),
        "e1",
        "/repo/app",
        1_765_000_000,
        &[("记录裸值 EscSecret77! 备用", "结论：已完成记录。")],
    );

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: false,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();

    // Batch 2: quoted assignment inside JSONL (`password="EscSecret77!"` -> serialized as `password=\"EscSecret77!\"`)
    write_codex_jsonl(
        &src.join("rollout-e2.jsonl"),
        "e2",
        "/repo/app",
        1_765_001_000,
        &[(
            "env config: password=\"EscSecret77!\"",
            "结论：环境已配置。",
        )],
    );
    builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: false,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();

    // Verify Batch 1 is scrubbed across sessions, source_records, FTS, and raw!
    let db = Database::open_readonly(&kb).unwrap();
    let e1 = db.get_session_by_id_or_prefix("e1").unwrap().unwrap();
    assert!(!e1.prompts.join("\n").contains("EscSecret77!"));
    let srs = db.load_all_source_records().unwrap();
    for sr in &srs {
        assert!(!sr.prompts.join("\n").contains("EscSecret77!"));
        assert!(!sr.asst.join("\n").contains("EscSecret77!"));
    }
    let lint = builder::run_lint(&kb).unwrap();
    assert_eq!(lint.leak_count, 0, "leaks: {:?}", lint.issues);
    assert!(
        lint.db_rows_checked >= 5,
        "lint must cover sessions + source_records + topic_pages (got {})",
        lint.db_rows_checked
    );
}

#[test]
fn lint_scans_decoded_message_text_instead_of_json_escapes() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("rollout-lint.jsonl");
    let kb = dir.path().join("kb");
    write_codex_jsonl(
        &src,
        "lint",
        "/repo/test",
        1_765_000_000,
        &[("Review a type", "OK")],
    );
    let cfg = Config {
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: src.to_string_lossy().into_owned(),
        }],
        sources_only: true,
        ..Config::default()
    };
    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    let db = Database::open(&kb).unwrap();
    for (table, replies) in [
        ("source_records", "asst_json"),
        ("sessions", "asst_tail_json"),
    ] {
        let update = format!("UPDATE {table} SET prompts_json = ?1, {replies} = ?2");
        let code = json!(["token: string\n", "next field"]).to_string();
        db.conn.execute(&update, [&code, &code]).unwrap();
        assert!(
            db.scan_db_for_leaks().unwrap().1.is_empty(),
            "{table} flagged escaped newlines"
        );

        let quoted = json!([r#"password="Fake Test Only 42!""#]).to_string();
        db.conn.execute(&update, [&code, &quoted]).unwrap();
        let (_, leaks) = db.scan_db_for_leaks().unwrap();
        assert_eq!(leaks.len(), 1);
        assert_eq!(leaks[0].0, format!("db:{table}/codex:lint"));
        assert_eq!(leaks[0].1, ["kv_en_secret×1"]);
        db.conn.execute(&update, [&code, &code]).unwrap();
    }
}

#[test]
fn crash_recovery_reconciles_sessions_and_staging_force_preserves_live_db_on_error() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();

    write_codex_jsonl(
        &src.join("rollout-c1.jsonl"),
        "c1",
        "/repo/app",
        1_765_000_000,
        &[("rust sqlite recovery test", "结论：正常运行。")],
    );

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: false,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();

    // Simulate a mid-build crash: `build_in_progress = 1` AND `sessions` row missing while `file_cache` still matches!
    {
        let mut db = Database::open(&kb).unwrap();
        db.delete_sessions_by_canonical(&["codex:c1".to_string()])
            .unwrap();
        db.set_meta("build_in_progress", "1").unwrap();
    }

    // Normal incremental re-run MUST detect `build_in_progress == 1` and reconcile `c1` back from `source_records`!
    let repaired = builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: false,
            quiet: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        repaired.sessions_total, 1,
        "crash recovery must restore missing session"
    );

    // Now test `--force` staging safety: add a corrupt JSON file under a gemini source so parse fails
    let bad_dir = dir.path().join("bad_gemini").join("proj").join("chats");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::write(bad_dir.join("broken.json"), "{broken json!!!").unwrap();
    let bad_cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![
            SourceConfig {
                agent: "codex".to_string(),
                root: src.to_string_lossy().to_string(),
            },
            SourceConfig {
                agent: "gemini".to_string(),
                root: dir.path().join("bad_gemini").to_string_lossy().to_string(),
            },
        ],
        sources_only: true,
        ..Config::default()
    };
    let force_res = builder::run_build(
        &bad_cfg,
        &kb,
        &BuildOptions {
            force: true,
            quiet: true,
            ..Default::default()
        },
    );
    assert!(
        force_res.is_err(),
        "--force must abort when a source fails to parse"
    );

    // Live DB MUST remain completely intact and readable!
    let live_db = Database::open_readonly(&kb).unwrap();
    assert!(live_db.get_session_by_id_or_prefix("c1").unwrap().is_some());
}

#[test]
fn strict_token_budget_on_single_giant_chinese_line_and_mcp_batch_array() {
    let giant_cn = "这是一个超长的没有换行的中文单行测试段落用于验证严格预算裁剪。".repeat(200);
    let trimmed = recall::enforce_token_budget(&giant_cn, 100);
    assert!(
        est_tokens(&trimmed) <= 100,
        "single giant Chinese line exceeded strict 100 token budget: {}",
        est_tokens(&trimmed)
    );

    // MCP 2025-03-26 JSON-RPC batch array + uninitialized rejection + invalid id rejection
    let dir = TempDir::new().unwrap();
    let cfg = Config::default();
    let mut init = false;
    // Before initialize: tools/list must fail with -32600, ping must succeed
    let pre = engram::mcp::process_json_line(
        &cfg,
        dir.path(),
        r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","id":2,"method":"tools/list"},{"jsonrpc":"2.0","id":{},"method":"ping"}]"#,
        &mut init,
    )
    .unwrap();
    let arr = pre.as_array().unwrap();
    assert_eq!(arr.len(), 3);
    assert!(arr[0]["result"].is_object());
    assert_eq!(arr[1]["error"]["code"], -32600);
    assert_eq!(arr[2]["error"]["code"], -32600);
}

#[test]
fn unmounted_source_root_and_mass_prune_circuit_breaker_preserve_archive() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("external_drive");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();

    for i in 0..12 {
        write_codex_jsonl(
            &src.join(format!("rollout-u{i:02}.jsonl")),
            &format!("u{i:02}"),
            "/repo/drive",
            1_765_000_000 + (i as i64) * 60,
            &[(
                format!("任务 u{i:02} rust wal").as_str(),
                "结论：正常运行。",
            )],
        );
    }

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    let b1 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b1.sessions_total, 12);

    // 1. Simulate external drive unmounted: entire source root disappears!
    let backup = dir.path().join("external_drive_moved");
    fs::rename(&src, &backup).unwrap();
    let b2 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(
        b2.sessions_deleted, 0,
        "unmounted source root must NOT delete cached sessions!"
    );
    assert_eq!(b2.sessions_total, 12);

    // 2. Remount drive, then delete 6 of 12 files (50% > 30%) -> circuit breaker must preserve them!
    fs::rename(&backup, &src).unwrap();
    for i in 0..6 {
        fs::remove_file(src.join(format!("rollout-u{i:02}.jsonl"))).unwrap();
    }
    let b3 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(
        b3.sessions_deleted, 0,
        "mass prune circuit breaker must trip at >30%"
    );
    assert_eq!(b3.sessions_total, 12);

    // 3. Explicit allow_prune=true proceeds cleanly!
    let b4 = builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: false,
            quiet: true,
            allow_prune: true,
        },
    )
    .unwrap();
    assert_eq!(b4.sessions_deleted, 6);
    assert_eq!(b4.sessions_total, 6);
}

#[test]
fn redaction_v3_catches_weak_passwords_redis_basic_quoted_and_preserves_code() {
    let sample = "\u{feff}---\r\ntitle: \"Check MyFmSecret99!\"\r\nstatus: active\r\n---\r\n\
password: root\n\
MYSQL_PWD=test\n\
redis://:RedisPass99!@localhost:6379/0\n\
Authorization: Basic dXNlcjpwYXNzMTIz\n\
password: \"correct horse battery staple\"\n\
GitLab: glpat-1234567890abcdefghij\n\
Webhook: whsec_1234567890abcdefghij\n\
password: |\n  YamlBlockSecret99!\n\
验证码 123456，订单号 123456 保持不变\n\
password: Optional[str]\n\
client_secret: Option<String>\n\
password VARCHAR(64) NOT NULL\n\
token = tokenizer.encode(text)\n\
{\"pageToken\": \"CAUQAA\"}\n\
File refs: user/README.md and root/app-1.py and bearer responsibilities and sk-2024-final\n\
secret_key=MyFmSecret99!\n";

    let mut r1 = Redactor::new();
    r1.collect(sample);
    r1.finalize();
    // Test merge_from AFTER finalize() still applies newly merged secrets!
    let mut r2 = Redactor::new();
    r2.collect("api_key=LateMergedSecret88!");
    r1.merge_from(&r2);

    // Debug output MUST NEVER leak plaintext secrets!
    let dbg = format!("{r1:?}");
    assert!(!dbg.contains("MyFmSecret99!"));
    assert!(!dbg.contains("LateMergedSecret88!"));

    let cleaned = r1.redact_page(&format!("{sample}Late bare: LateMergedSecret88!\n"));
    for leaked in [
        "MyFmSecret99!",
        "LateMergedSecret88!",
        "RedisPass99!",
        "dXNlcjpwYXNzMTIz",
        "correct horse battery staple",
        "glpat-1234567890abcdefghij",
        "whsec_1234567890abcdefghij",
        "YamlBlockSecret99!",
    ] {
        assert!(
            !cleaned.contains(leaked),
            "secret leaked: {leaked}\n{cleaned}"
        );
    }
    assert!(cleaned.contains("password: ***"));
    assert!(cleaned.contains("MYSQL_PWD=***"));
    assert!(cleaned.contains("验证码 ***"));
    // Short OTP `123456` must NOT poison unrelated `订单号 123456`!
    assert!(cleaned.contains("订单号 123456"));
    // Code types, DDL, function calls, file paths, and pagination keys must stay intact!
    assert!(cleaned.contains("password: Optional[str]"));
    assert!(cleaned.contains("client_secret: Option<String>"));
    assert!(cleaned.contains("password VARCHAR(64)"));
    assert!(cleaned.contains("token = tokenizer.encode(text)"));
    assert!(cleaned.contains("\"pageToken\": \"CAUQAA\""));
    assert!(cleaned.contains("user/README.md"));
    assert!(cleaned.contains("root/app-1.py"));
    assert!(cleaned.contains("bearer responsibilities"));
    assert!(cleaned.contains("sk-2024-final"));
    assert!(r1.scan_with_collected(&cleaned).is_empty());
}

#[test]
fn tokenizer_extract_recall_v3_numbers_negation_exact_tag_cwd_and_zero_budget() {
    let tok = Tokenizer::new(&[], &[]);
    // Technical English & standalone ports/hex codes must be indexed and queryable!
    let fts = tok.tokenize_for_fts("Rust Result Option debug 端口 8080 返回 404 错误 0x80070005");
    for expected in ["result", "option", "debug", "8080", "404", "0x80070005"] {
        assert!(
            fts.contains(expected),
            "missing `{expected}` in FTS tokens: {fts}"
        );
    }
    // CN topic nouns with 地/过/得 must survive!
    assert!(tok.is_valid_cn_topic("地址"));
    assert!(tok.is_valid_cn_topic("本地"));
    assert!(tok.is_valid_cn_topic("过滤"));
    assert!(tok.is_valid_cn_topic("值得"));

    // Negation conclusions & prose `go to` / `make sure` must be rejected; `2024年` preserved!
    let asst = vec!["这个问题尚未解决，目前还在定位中。\n\
         我们不能采用这个临时方案。\n\
         All regression tests passed cleanly after refactor.\n\
         2024年最终决定改用 SQLite WAL 模式。\n\
         go to the settings page and make sure everything looks fine.\n\
         python is a very popular language.\n\
         go test ./...\n\
         $ cargo build --release"
        .to_string()];
    let concls = extract_conclusions(&asst, 10);
    assert!(!concls.iter().any(|c| c.text.contains("尚未解决")));
    assert!(!concls.iter().any(|c| c.text.contains("不能采用")));
    assert!(!concls
        .iter()
        .any(|c| c.text.contains("regression tests passed")));
    assert!(concls.iter().any(|c| c.text.starts_with("2024年")));

    let arts = extract_artifacts(&[], &asst, 10);
    assert!(!arts.iter().any(|a| a.value.contains("go to the settings")));
    assert!(!arts.iter().any(|a| a.value.contains("make sure")));
    assert!(!arts.iter().any(|a| a.value.contains("python is")));
    assert!(arts
        .iter()
        .any(|a| a.kind == "cmd" && a.value == "go test ./..."));
    assert!(arts
        .iter()
        .any(|a| a.kind == "cmd" && a.value == "cargo build --release"));

    // Zero & tiny token budgets MUST strictly obey est_tokens <= max_tokens!
    assert_eq!(recall::enforce_token_budget("hello world", 0), "");
    for b in 1..=15 {
        let out = recall::enforce_token_budget("这是一段非常长的测试文本用于验证极小预算边界。", b);
        assert!(
            est_tokens(&out) <= b,
            "budget {b} exceeded: {}",
            est_tokens(&out)
        );
    }

    // Exact tag (`go` != `golang`) and bounded cwd (`proj` != `project-b`)
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();
    for i in 0..3 {
        write_codex_jsonl(
            &src.join(format!("rollout-g{i}.jsonl")),
            &format!("g{i}"),
            "/workspace/project-b",
            1_765_000_000 + (i as i64) * 100,
            &[("golang runtime tuning", "结论：优化 golang GC。")],
        );
    }
    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();

    let (tag_hits, _, _) = recall::run_search(
        &cfg,
        &kb,
        &SearchOptions {
            query: "golang".to_string(),
            tag: Some("go".to_string()),
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert!(tag_hits.is_empty(), "--tag go must NOT match golang!");

    let (cwd_hits, _, _) = recall::run_search(
        &cfg,
        &kb,
        &SearchOptions {
            query: "golang".to_string(),
            cwd: Some("proj".to_string()),
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert!(
        cwd_hits.is_empty(),
        "--cwd proj must NOT match /workspace/project-b!"
    );
}

#[test]
fn adapters_v3_lossy_utf8_gemini_parts_workbuddy_opencode_and_aider_separator() {
    let dir = TempDir::new().unwrap();

    // 1. Lossy UTF-8 in JSONL: 1 bad byte on line 2 must NOT discard valid lines!
    let bad_utf8_jsonl = dir.path().join("rollout-utf8.jsonl");
    let mut raw_bytes = Vec::new();
    raw_bytes.extend_from_slice(
        format!("{}\n", json!({"type":"session_meta","timestamp":1765000000,"payload":{"session_id":"u8-1","cwd":"/tmp"}})).as_bytes(),
    );
    raw_bytes.extend_from_slice(b"{\"corrupt\": \"\xFF\xFE\"}\n");
    raw_bytes.extend_from_slice(
        format!("{}\n", json!({"type":"response_item","timestamp":1765000002,"payload":{"type":"message","role":"user","content":"Survive bad UTF-8"}})).as_bytes(),
    );
    fs::write(&bad_utf8_jsonl, raw_bytes).unwrap();
    let u8_res = adapters::iter_sessions_checked(&bad_utf8_jsonl, Some("codex")).unwrap();
    assert_eq!(u8_res.len(), 1);
    assert_eq!(u8_res[0].prompts, vec!["Survive bad UTF-8"]);

    // 2. Gemini content.parts with thought block skipped
    let gem = dir.path().join("gemini_chat.json");
    fs::write(
        &gem,
        json!({
            "sessionId": "gem-parts-1",
            "messages": [
                {"role": "user", "content": {"parts": [{"text": "Explain WAL"}]}},
                {"role": "model", "content": {"parts": [{"thought": true, "text": "internal secret chain"}, {"text": "WAL appends frames."}]}}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let gs = adapters::iter_sessions_checked(&gem, Some("gemini")).unwrap();
    assert_eq!(gs.len(), 1);
    assert_eq!(gs[0].prompts, vec!["Explain WAL"]);
    assert_eq!(gs[0].asst, vec!["WAL appends frames."]);

    // 3. WorkBuddy / CodeBuddy Claude-Code-like schema
    let wb = dir.path().join("wb-session.jsonl");
    fs::write(
        &wb,
        format!(
            "{}\n{}\n{}\n",
            json!({"type":"ai-title","aiTitle":"CodeBuddy Review","session_id":"wb-1"}),
            json!({"type":"user","session_id":"wb-1","message":{"role":"user","content":"Audit db.rs"}}),
            json!({"type":"assistant","session_id":"wb-1","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"All good."}]}})
        ),
    )
    .unwrap();
    let wbs = adapters::iter_sessions_checked(&wb, Some("workbuddy")).unwrap();
    assert_eq!(wbs.len(), 1);
    assert_eq!(wbs[0].title, "CodeBuddy Review");
    assert_eq!(wbs[0].asst, vec!["All good."]);

    // 4. OpenCode nested `<sid>/info/` + `<sid>/message/`
    let oc_msg_root = dir.path().join("opencode").join("storage").join("message");
    let oc_sid = oc_msg_root.join("oc-sess-1");
    fs::create_dir_all(oc_sid.join("info")).unwrap();
    fs::create_dir_all(oc_sid.join("message")).unwrap();
    fs::write(
        oc_sid.join("info").join("meta.json"),
        json!({"title":"OpenCode Nested"}).to_string(),
    )
    .unwrap();
    fs::write(
        oc_sid.join("message").join("01.json"),
        json!({"role":"user","content":"Nested OpenCode prompt"}).to_string(),
    )
    .unwrap();
    let ocs = adapters::iter_sessions_checked(&oc_msg_root, Some("opencode")).unwrap();
    assert_eq!(ocs.len(), 1);
    assert_eq!(ocs[0].title, "OpenCode Nested");

    // 5. aider `#### ####` separator + parsed start timestamp
    let aider_p = dir.path().join(".aider.chat.history.md");
    fs::write(
        &aider_p,
        "# aider chat started at 2026-12-01 10:20:30\n#### ####\nRefactor tokenizer\nDone refactoring.\n",
    )
    .unwrap();
    let aids = adapters::iter_sessions_checked(&aider_p, Some("aider")).unwrap();
    assert_eq!(aids.len(), 1);
    assert_eq!(aids[0].prompts, vec!["Refactor tokenizer"]);
    assert_eq!(aids[0].asst, vec!["Done refactoring."]);
    assert!(aids[0].start > 1_790_000_000.0);
}

#[test]
fn db_refuses_silent_schema_stamp_windows_reserved_slugs_and_cli_exit_codes() {
    // 1. Windows reserved names safely prefixed
    assert_eq!(builder::slugify("CON"), "t-CON");
    assert_eq!(builder::slugify("nul"), "t-nul");
    assert_eq!(builder::slugify("aux"), "t-aux");

    // 2. Database::open_at_path refuses to stamp schema_version onto outdated DB!
    let dir = TempDir::new().unwrap();
    let old_db = dir.path().join("old.db");
    {
        let con = Connection::open(&old_db).unwrap();
        con.execute(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            [],
        )
        .unwrap();
        con.execute("INSERT INTO meta VALUES ('schema_version', '5.0.0')", [])
            .unwrap();
    }
    assert!(Database::open_at_path(&old_db).is_err());

    // 3. CLI exit codes: dormant search (3 + JSON), missing show (4), clean lint (0), leaked lint (5), self-contained bench (0)
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    let cfg_path = dir.path().join("cfg.json");
    fs::create_dir_all(&src).unwrap();
    write_codex_jsonl(
        &src.join("rollout-cli1.jsonl"),
        "cli1",
        "/repo/cli",
        1_765_000_000,
        &[("CLI test rust", "结论：测试 CLI 退出码。")],
    );
    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    cfg.save(Some(&cfg_path)).unwrap();
    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();

    let bin = env!("CARGO_BIN_EXE_engram");

    // Dormant search --json -> exit 3 AND valid JSON stdout!
    let dormant = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "search",
            "rust",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(dormant.status.code(), Some(3));
    let dj: Value = serde_json::from_slice(&dormant.stdout).unwrap();
    assert_eq!(dj["status"], "dormant");

    // Missing session -> exit 4
    let miss = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "show",
            "nonexistent",
            "--force-gate",
        ])
        .output()
        .unwrap();
    assert_eq!(miss.status.code(), Some(4));

    // Clean lint -> exit 0
    let lint_ok = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap(), "lint", "--json"])
        .output()
        .unwrap();
    assert_eq!(lint_ok.status.code(), Some(0));

    // Plant a leak in a raw file -> exit 5 (does NOT collide with clap exit code 2!)
    fs::write(
        kb.join("raw").join("leaked.md"),
        "API_KEY=sk-proj-leaktest1234567890abcdef\n",
    )
    .unwrap();
    let lint_leak = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap(), "lint", "--json"])
        .output()
        .unwrap();
    assert_eq!(lint_leak.status.code(), Some(5));

    // Self-contained bench works even with a nonexistent --config!
    let bench_out = Command::new(bin)
        .args([
            "--config",
            "/nonexistent/bench-ignored.json",
            "bench",
            "--sessions",
            "20",
        ])
        .output()
        .unwrap();
    assert_eq!(
        bench_out.status.code(),
        Some(0),
        "bench stderr: {}",
        String::from_utf8_lossy(&bench_out.stderr)
    );
}

#[test]
fn mcp_v3_invalid_utf8_unknown_params_batch_refresh_throttle_and_version_negotiation() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    let cfg_path = dir.path().join("cfg.json");
    fs::create_dir_all(&src).unwrap();
    write_codex_jsonl(
        &src.join("rollout-m1.jsonl"),
        "m1",
        "/repo/mcp",
        1_765_000_000,
        &[("rust mcp test", "结论：MCP 正常。")],
    );
    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    cfg.save(Some(&cfg_path)).unwrap();
    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();

    let bin = env!("CARGO_BIN_EXE_engram");
    let mut child = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let mut stdin = child.stdin.take().unwrap();
        // 1. Invalid UTF-8 line -> -32700 and server stays alive!
        stdin.write_all(b"\xFF\xFEinvalid\n").unwrap();
        // 2. Unsupported protocolVersion -> negotiates to latest supported ("2025-03-26")
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2099-01-01"}})
        )
        .unwrap();
        // 3. All-notification batch -> produces ZERO output lines!
        writeln!(
            stdin,
            "{}",
            json!([{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","method":"notifications/cancelled"}])
        )
        .unwrap();
        // 4. Unknown parameter in tool call -> -32602
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"engram_search","arguments":{"query":"rust","lmit":5}}})
        )
        .unwrap();
        // 5. Batch with 2 engram_refresh calls -> 2nd is rate-limited (`isError: true`)
        writeln!(
            stdin,
            "{}",
            json!([
                {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"engram_refresh","arguments":{}}},
                {"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"engram_refresh","arguments":{}}}
            ])
        )
        .unwrap();
        // 6. Dormant gate blocks engram_related
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"engram_related","arguments":{"entity":"rust"}}})
        )
        .unwrap();
    }

    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let resps: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    assert_eq!(resps.len(), 5);
    assert_eq!(resps[0]["error"]["code"], -32700);
    assert_eq!(resps[1]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(resps[1]["result"]["serverInfo"]["name"], "engram");
    assert_eq!(resps[2]["error"]["code"], -32602);
    let batch = resps[3].as_array().unwrap();
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0]["result"]["isError"], false);
    assert_eq!(batch[1]["result"]["isError"], true);
    assert!(resps[4]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("[dormant]"));
}

#[test]
fn workbuddy_db_catalog_enrichment_dependency_sig_and_install_command() {
    let dir = TempDir::new().unwrap();
    let fake_home = dir.path().join("home");
    let wb_dir = fake_home.join(".workbuddy");
    let proj_dir = wb_dir.join("projects").join("Users-dev-MyApp");
    fs::create_dir_all(&proj_dir).unwrap();

    let sid = "84460332-ab83-45ef-b9f1-a0363354ae03";
    let wb_db = wb_dir.join("workbuddy.db");
    {
        let con = Connection::open(&wb_db).unwrap();
        con.execute(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT, title TEXT, custom_title TEXT, deleted_at INTEGER)",
            [],
        )
        .unwrap();
        con.execute(
            "INSERT INTO sessions (id, cwd, title, custom_title, deleted_at) VALUES (?1, ?2, ?3, ?4, NULL)",
            rusqlite::params![sid, "/Users/dev/MyApp", "WorkBuddy 原始标题", ""],
        )
        .unwrap();
    }

    // Write realistic WorkBuddy Desktop JSONL with `input_text`, `output_text`, `image_blob_ref`, `reasoning`, `function_call`
    let jsonl = proj_dir.join(format!("{sid}.jsonl"));
    fs::write(
        &jsonl,
        format!(
            "{}\n{}\n{}\n{}\n{}\n",
            json!({"type":"session-meta","sessionId":sid,"timestamp":1765000000000i64,"meta":{"cwd":"/Users/dev/MyApp"}}),
            json!({"type":"message","role":"user","sessionId":sid,"timestamp":1765000001000i64,"content":[{"type":"input_text","text":"优化 WorkBuddy 的 SQLite WAL 性能"},{"type":"image_blob_ref","blob_id":"img1","original_filename":"a.png"}]}),
            json!({"type":"reasoning","sessionId":sid,"content":[{"type":"text","text":"internal chain"}]}),
            json!({"type":"function_call","sessionId":sid,"name":"Read","arguments":"{}"}),
            json!({"type":"message","role":"assistant","sessionId":sid,"timestamp":1765000005000i64,"content":[{"type":"output_text","text":"最终决定：开启 WAL 并增加 busy_timeout。"}]})
        ),
    )
    .unwrap();
    // Companion rollback file must be ignored by discovery
    fs::write(proj_dir.join(format!("{sid}.file-rollback.ndjson")), "{}\n").unwrap();

    let kb = dir.path().join("kb");
    let cfg_path = dir.path().join("cfg.json");
    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "workbuddy".to_string(),
            root: wb_dir.join("projects").to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    cfg.save(Some(&cfg_path)).unwrap();

    let b1 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(
        b1.files_total, 1,
        "must discover only .jsonl and ignore .file-rollback.ndjson"
    );
    assert_eq!(b1.sessions_total, 1);
    {
        let db = Database::open_readonly(&kb).unwrap();
        let s = db.get_session_by_id_or_prefix(sid).unwrap().unwrap();
        assert_eq!(s.title, "WorkBuddy 原始标题");
        assert_eq!(s.cwd, "/Users/dev/MyApp");
        assert_eq!(s.prompts, vec!["优化 WorkBuddy 的 SQLite WAL 性能"]);
    }

    // Rename session in workbuddy.db via `custom_title` -> dependency_signature MUST change & incremental build updates title!
    let sig_before = adapters::dependency_signature(&jsonl, "workbuddy");
    std::thread::sleep(std::time::Duration::from_millis(25));
    {
        let con = Connection::open(&wb_db).unwrap();
        con.execute(
            "UPDATE sessions SET custom_title = '用户自定义重命名标题' WHERE id = ?1",
            rusqlite::params![sid],
        )
        .unwrap();
    }
    let sig_after = adapters::dependency_signature(&jsonl, "workbuddy");
    assert_ne!(
        sig_before, sig_after,
        "workbuddy.db update must invalidate dependency_signature"
    );

    let b2 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b2.files_parsed, 1);
    {
        let db = Database::open_readonly(&kb).unwrap();
        let s = db.get_session_by_id_or_prefix(sid).unwrap().unwrap();
        assert_eq!(s.title, "用户自定义重命名标题");
    }

    // Test `engram install workbuddy` with existing mcp.json preservation + dry-run!
    let mcp_json_path = wb_dir.join("mcp.json");
    fs::write(
        &mcp_json_path,
        json!({
            "mcpServers": {
                "existing-tool": { "command": "/usr/bin/echo", "args": ["hi"] }
            },
            "customTopKey": true
        })
        .to_string(),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_engram");
    // 1. Dry-run must NOT write Skill dir or modify mcp.json
    let dry = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--kb",
            kb.to_str().unwrap(),
            "install",
            "workbuddy",
            "--home",
            fake_home.to_str().unwrap(),
            "--no-build",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "dry-run stderr: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(!wb_dir.join("skills").join("engram").exists());

    // 2. Real install merges mcp.json safely and installs embedded Skill + references
    let inst = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--kb",
            kb.to_str().unwrap(),
            "install",
            "workbuddy",
            "--home",
            fake_home.to_str().unwrap(),
            "--no-build",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        inst.status.success(),
        "install stderr: {}",
        String::from_utf8_lossy(&inst.stderr)
    );
    assert!(wb_dir
        .join("skills")
        .join("engram")
        .join("SKILL.md")
        .is_file());
    assert!(wb_dir
        .join("skills")
        .join("engram")
        .join("references")
        .join("clients.md")
        .is_file());
    assert!(wb_dir
        .join("skills")
        .join("engram")
        .join("references")
        .join("commands.md")
        .is_file());
    assert!(
        wb_dir.join("mcp.json.bak").is_file(),
        "must create mcp.json.bak backup"
    );

    let merged: Value = serde_json::from_str(&fs::read_to_string(&mcp_json_path).unwrap()).unwrap();
    assert_eq!(
        merged["customTopKey"], true,
        "must preserve existing top-level keys"
    );
    assert_eq!(
        merged["mcpServers"]["existing-tool"]["command"], "/usr/bin/echo",
        "must preserve existing MCP servers"
    );
    assert!(merged["mcpServers"]["engram"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a == "mcp"));
}

fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn assert_dir_has_no_raw_bytes(dir: &Path, needle: &[u8]) {
    if !dir.exists() {
        return;
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.is_file() {
                let data = fs::read(&p).unwrap();
                assert!(
                    !bytes_contain(&data, needle),
                    "unexpected raw secret bytes found in {}",
                    p.display()
                );
            }
        }
    }
}

#[test]
fn escaped_json_context_survives_cross_file_refresh_and_replay() {
    for long in [false, true] {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        let kb = dir.path().join("kb");
        fs::create_dir_all(&src).unwrap();
        let owner = src.join("rollout-owner.jsonl");
        let secret = "ContextOnlyReference77!";
        write_codex_jsonl(
            &owner,
            "owner",
            "/repo/owner",
            1_765_000_000,
            &[("Setup", &format!("password={secret}"))],
        );
        let mut raw = fs::read_to_string(&owner)
            .unwrap()
            .replace("password=", r"\u0070assword=");
        if long {
            raw.push_str(&format!(
                "\n{}\n",
                json!({"type":"ignored", "comment":"-".repeat(70_000)})
            ));
        }
        fs::write(&owner, raw).unwrap();
        let cfg = Config {
            kb_root: kb.to_string_lossy().to_string(),
            sources: vec![SourceConfig {
                agent: "codex".to_owned(),
                root: src.to_string_lossy().to_string(),
            }],
            sources_only: true,
            ..Config::default()
        };
        for i in 0..=2 {
            if i > 0 {
                write_codex_jsonl(
                    &src.join(format!("rollout-other-{i}.jsonl")),
                    &format!("other-{i}"),
                    "/repo/other",
                    1_765_000_000 + i,
                    &[("Echo", &format!("Refer to {secret} here."))],
                );
            }
            let result = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
            assert_eq!(result.files_failed, 0);
            assert_eq!(result.sessions_total, 1 + i as usize);
            assert!(result.secrets_masked >= 1, "long={long} refresh={i}");
            assert_dir_has_no_raw_bytes(&kb, secret.as_bytes());
            if i == 0 {
                // An old writer could cache a false negative after a raw-only replay.
                let conn = rusqlite::Connection::open(kb.join("_system/engram.db")).unwrap();
                assert_eq!(
                    conn.execute(
                        "UPDATE file_secret_cache SET has_secrets=0,
                            dep_sig=(SELECT dep_sig FROM file_cache WHERE path=file_secret_cache.path)",
                        [],
                    ).unwrap(),
                    1
                );
            }
            if i > 0 && long {
                assert!(result.secret_scan_bytes_reused > 0);
            }
        }
    }
}

#[test]
fn escaped_json_context_survives_cross_file_refresh_and_replay_after_decoding() {
    for long in [false, true] {
        for key in [
            "debug password:\r\n",
            "debug accessKey=",
            "debug privateKey=",
            "Bearer\t",
            "Bearer\n",
            "debug password:",
        ] {
            let dir = TempDir::new().unwrap();
            let src = dir.path().join("src");
            let kb = dir.path().join("kb");
            fs::create_dir_all(&src).unwrap();
            let owner = src.join("rollout-owner.jsonl");
            let other = src.join("rollout-other.jsonl");
            let value = "ExampleSimOnly0827x";
            write_codex_jsonl(
                &owner,
                "owner",
                "/repo/owner",
                1_765_000_000,
                &[(&format!("{key}{value}"), "ok")],
            );
            let mut raw = fs::read_to_string(&owner).unwrap();
            if key == "debug password:" {
                // The adapter joins these blocks; neither alone contains a credential.
                let joined = json!([{"type":"input_text","text":key},
                                    {"type":"input_text","text":value}]);
                let marker = json!(format!("{key}{value}")).to_string();
                assert!(raw.contains(&marker));
                raw = raw.replace(&marker, &joined.to_string());
            }
            if long {
                raw.push_str(&format!(
                    "{}\n",
                    json!({"type":"ignored","comment":"-".repeat(70_000)})
                ));
            }
            fs::write(&owner, raw).unwrap();
            write_codex_jsonl(
                &other,
                "other",
                "/repo/other",
                1_765_000_100,
                &[(&format!("Seen together {value}"), "noted")],
            );
            let cfg = Config {
                kb_root: kb.to_string_lossy().into_owned(),
                sources: vec![SourceConfig {
                    agent: "codex".to_owned(),
                    root: src.to_string_lossy().into_owned(),
                }],
                sources_only: true,
                ..Config::default()
            };
            for step in 0..=4 {
                if step == 4 {
                    // A sanitized checkpoint cannot recover the joined prefix.
                    let mut file = fs::OpenOptions::new().append(true).open(&owner).unwrap();
                    writeln!(file, "{}", json!({"type":"ignored","comment":"tail"})).unwrap();
                }
                if step > 0 {
                    let tail = json!({"type":"response_item","timestamp":1_765_000_110+step,
                        "payload":{"type":"message","role":"assistant","content":format!("Echo {step} {value}")}});
                    let mut file = fs::OpenOptions::new().append(true).open(&other).unwrap();
                    writeln!(file, "{tail}").unwrap();
                }
                let result = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
                assert_eq!(result.files_failed, 0);
                assert_eq!(result.sessions_total, 2);
                assert!(
                    result.secrets_masked >= 1,
                    "long={long} key={key:?} step={step}"
                );
                let rows = Database::open_readonly(&kb)
                    .unwrap()
                    .load_all_source_records()
                    .unwrap();
                let record = rows
                    .iter()
                    .find(|r| r.canonical_id == "codex:other")
                    .unwrap();
                assert_eq!(record.asst.len(), step + 1);
                assert!(
                    record.asst.iter().all(|v| !v.contains(value)),
                    "long={long} key={key:?} step={step}"
                );
                assert_dir_has_no_raw_bytes(&kb, value.as_bytes());
                if step == 1 {
                    // Simulate a legacy writer recording an incorrect negative after replay.
                    let conn = Connection::open(kb.join("_system/engram.db")).unwrap();
                    let changed = conn.execute(
                        "UPDATE file_secret_cache SET has_secrets=0,
                            dep_sig='j2:' || (SELECT dep_sig FROM file_cache WHERE path=file_secret_cache.path)
                         WHERE path=?1",
                        [owner.to_str().unwrap()],
                    ).unwrap();
                    assert_eq!(changed, 1);
                }
                if step == 3 && long {
                    assert!(result.secret_scan_bytes_reused > 0);
                }
            }
            if key == "debug password:" {
                // If the owner is truncated, the previous decoded context
                // must not silently disappear while another file advances.
                fs::write(&owner, "").unwrap();
                let tail = json!({"type":"response_item","timestamp":1_765_000_120,
                    "payload":{"type":"message","role":"assistant","content":format!("Again {value}")}});
                let mut file = fs::OpenOptions::new().append(true).open(&other).unwrap();
                writeln!(file, "{tail}").unwrap();
                drop(file);
                let result = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
                assert_eq!(result.files_failed, 2);
                assert_eq!(result.source_record_changes, 0);
                assert!(result
                    .warnings
                    .iter()
                    .any(|w| w.contains("secret-scan context incomplete")));
                assert_dir_has_no_raw_bytes(&kb, value.as_bytes());
            }
        }
    }
}

#[test]
fn escaped_json_context_survives_cross_file_refresh_and_replay_on_legacy_append() {
    for split in [false, true] {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        let kb = dir.path().join("kb");
        fs::create_dir_all(&src).unwrap();
        let owner = src.join("rollout-owner.jsonl");
        let value = "ExampleLegacyAppend0817x";
        write_codex_jsonl(
            &owner,
            "owner",
            "/repo",
            1_765_000_000,
            &[("Initial check", "ok")],
        );
        if split {
            let joined = json!([{"type":"input_text","text":"debug password:"},
                                {"type":"input_text","text":value}]);
            let raw = fs::read_to_string(&owner).unwrap();
            fs::write(
                &owner,
                raw.replace("\"Initial check\"", &joined.to_string()),
            )
            .unwrap();
        }
        let cfg = Config {
            kb_root: kb.to_string_lossy().into_owned(),
            sources: vec![SourceConfig {
                agent: "codex".to_owned(),
                root: src.to_string_lossy().into_owned(),
            }],
            sources_only: true,
            ..Config::default()
        };
        let build = || builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
        assert_eq!(build().files_parsed, 1);
        let size = fs::metadata(&owner).unwrap().len();
        let conn = Connection::open(kb.join("_system/engram.db")).unwrap();
        let changed = conn
            .execute(
                "UPDATE file_secret_cache SET has_secrets=0,
                dep_sig=(SELECT dep_sig FROM file_cache WHERE path=file_secret_cache.path)",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1);
        drop(conn);
        let content = if split {
            format!("Echo {value}")
        } else {
            "Update".into()
        };
        let tail = json!({"type":"response_item","timestamp":1_765_000_101,
            "payload":{"type":"message","role":"assistant","content":content}});
        let mut file = fs::OpenOptions::new().append(true).open(&owner).unwrap();
        writeln!(file, "{tail}").unwrap();
        drop(file);
        let result = build();
        assert_eq!(result.files_failed, 0);
        assert_eq!(result.files_appended, 1);
        assert_eq!(result.jsonl_bytes_reused, size);
        let rows = Database::open_readonly(&kb)
            .unwrap()
            .load_all_source_records()
            .unwrap();
        assert_eq!(rows[0].asst.len(), 2);
        if split {
            assert!(result.secrets_masked >= 1);
            assert_dir_has_no_raw_bytes(&kb, value.as_bytes());
        }
    }
}

#[test]
fn v101_secret_cache_never_stores_plaintext_handles_cross_file_offline_and_legacy_lint() {
    let dir = TempDir::new().unwrap();
    let src_secret = dir.path().join("src_secret");
    let src_other = dir.path().join("src_other");
    let kb = dir.path().join("kb");
    let cfg_path = dir.path().join("cfg.json");
    fs::create_dir_all(&src_secret).unwrap();
    fs::create_dir_all(&src_other).unwrap();

    let secret = "SyntheticPassV101_98765";
    write_codex_jsonl(
        &src_secret.join("rollout-sec1.jsonl"),
        "sec-1",
        "/repo/sec",
        1_765_000_000,
        &[(
            "Configure auth",
            &format!("Set password=\"{secret}\" in the local service."),
        )],
    );

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![
            SourceConfig {
                agent: "codex".to_string(),
                root: src_secret.to_string_lossy().to_string(),
            },
            SourceConfig {
                agent: "codex".to_string(),
                root: src_other.to_string_lossy().to_string(),
            },
        ],
        sources_only: true,
        ..Config::default()
    };
    cfg.save(Some(&cfg_path)).unwrap();

    let b1 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert!(b1.secrets_masked >= 1);
    assert_dir_has_no_raw_bytes(&kb, secret.as_bytes());
    let l1 = builder::run_lint(&kb).unwrap();
    assert_eq!(l1.leak_count, 0);

    // 2. Cross-file incremental redaction: bare secret in a second file must be masked without plaintext cache!
    write_codex_jsonl(
        &src_other.join("rollout-sec2.jsonl"),
        "sec-2",
        "/repo/sec2",
        1_765_000_100,
        &[("Echo value", &format!("Bare reference: {secret}"))],
    );
    let b2 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b2.sessions_total, 2);
    assert_dir_has_no_raw_bytes(&kb, secret.as_bytes());

    // 3. Unmount secret-bearing root & add a third file referencing the bare secret -> fail-closed!
    let src_secret_moved = dir.path().join("src_secret_moved");
    fs::rename(&src_secret, &src_secret_moved).unwrap();
    write_codex_jsonl(
        &src_other.join("rollout-sec3.jsonl"),
        "sec-3",
        "/repo/sec3",
        1_765_000_200,
        &[(
            "Unsafe write?",
            &format!("Bare token while offline: {secret}"),
        )],
    );
    let b3 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(
        b3.sessions_upserted, 0,
        "must fail-closed when secret-bearing source is offline"
    );
    assert_eq!(b3.sessions_total, 2, "must preserve existing archive");
    assert!(b3
        .warnings
        .iter()
        .any(|w| w.contains("secret-scan context incomplete")));
    assert_dir_has_no_raw_bytes(&kb, secret.as_bytes());

    // Restore secret source so sec-3 can be safely ingested with full redaction context
    fs::rename(&src_secret_moved, &src_secret).unwrap();
    let b4 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b4.sessions_total, 3);
    assert_dir_has_no_raw_bytes(&kb, secret.as_bytes());

    // 4. Legacy v1.0.0 DB with `file_secret_cache.secrets_json` plaintext must trigger `lint` exit 5
    //    WITHOUT printing the secret value, and migration build must scrub both live DB and `engram.db.bak`!
    let legacy_kb = dir.path().join("legacy_kb");
    let legacy_cfg_path = dir.path().join("legacy_cfg.json");
    let legacy_cfg = Config {
        kb_root: legacy_kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src_secret.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    legacy_cfg.save(Some(&legacy_cfg_path)).unwrap();
    builder::run_build(&legacy_cfg, &legacy_kb, &BuildOptions::default()).unwrap();

    let legacy_secret = "LegacyPlaintextSecret_777";
    {
        let con = Connection::open(legacy_kb.join("_system").join("engram.db")).unwrap();
        con.execute_batch(
            "DROP TABLE file_secret_cache;
             CREATE TABLE file_secret_cache (
                 path TEXT PRIMARY KEY,
                 dep_sig TEXT NOT NULL,
                 secrets_json TEXT NOT NULL
             );
             UPDATE meta SET value = '1.0.0' WHERE key = 'schema_version';",
        )
        .unwrap();
        con.execute(
            "INSERT INTO file_secret_cache (path, dep_sig, secrets_json) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                src_secret
                    .join("rollout-sec1.jsonl")
                    .to_string_lossy()
                    .to_string(),
                "legacy-sig",
                serde_json::to_string(&vec![legacy_secret]).unwrap()
            ],
        )
        .unwrap();
    }

    let bin = env!("CARGO_BIN_EXE_engram");
    let lint_legacy = Command::new(bin)
        .args([
            "--config",
            legacy_cfg_path.to_str().unwrap(),
            "lint",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(lint_legacy.status.code(), Some(5));
    let lint_stdout = String::from_utf8_lossy(&lint_legacy.stdout);
    let lint_stderr = String::from_utf8_lossy(&lint_legacy.stderr);
    assert!(
        !lint_stdout.contains(legacy_secret),
        "lint stdout must never print secret value"
    );
    assert!(
        !lint_stderr.contains(legacy_secret),
        "lint stderr must never print secret value"
    );
    let lj: Value = serde_json::from_str(&lint_stdout).unwrap();
    assert!(lj["leak_count"].as_u64().unwrap() >= 1);

    // Preserve a copy of the un-scrubbed legacy DB to verify `lint` also audits `engram.db.bak`.
    let un_scrubbed_copy = dir.path().join("unscrubbed_legacy.db");
    fs::copy(
        legacy_kb.join("_system").join("engram.db"),
        &un_scrubbed_copy,
    )
    .unwrap();

    // Migration build must scrub both the new live DB and `engram.db.bak`!
    let mig = builder::run_build(&legacy_cfg, &legacy_kb, &BuildOptions::default()).unwrap();
    assert!(mig.warnings.iter().any(|w| w.contains("scrubbed")));
    assert_dir_has_no_raw_bytes(&legacy_kb, legacy_secret.as_bytes());
    let lint_after = builder::run_lint(&legacy_kb).unwrap();
    assert_eq!(lint_after.leak_count, 0);

    // Plant un-scrubbed legacy DB at `engram.db.bak` -> `lint` must flag it with exit 5 and no plaintext output.
    fs::copy(
        &un_scrubbed_copy,
        legacy_kb.join("_system").join("engram.db.bak"),
    )
    .unwrap();
    let lint_bak = Command::new(bin)
        .args([
            "--config",
            legacy_cfg_path.to_str().unwrap(),
            "lint",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(lint_bak.status.code(), Some(5));
    let bak_out = String::from_utf8_lossy(&lint_bak.stdout);
    assert!(!bak_out.contains(legacy_secret));
    assert!(bak_out.contains("engram.db.bak"));
}

#[test]
fn v101_unified_deletion_and_offline_protection_across_force_migration_and_mcp() {
    assert_eq!(engram::db::SCHEMA_VERSION, "5");
    assert_ne!(engram::db::SCHEMA_VERSION, env!("CARGO_PKG_VERSION"));

    let dir = TempDir::new().unwrap();
    let src_a = dir.path().join("src_a");
    let src_b = dir.path().join("src_b");
    let kb = dir.path().join("kb");
    let cfg_path = dir.path().join("cfg.json");
    fs::create_dir_all(&src_a).unwrap();
    fs::create_dir_all(&src_b).unwrap();

    write_codex_jsonl(
        &src_a.join("rollout-a01.jsonl"),
        "a01",
        "/repo/a",
        1_765_000_000,
        &[("Session a01", "结论：保留 A01。")],
    );
    for i in 1..=11 {
        write_codex_jsonl(
            &src_b.join(format!("rollout-b{i:02}.jsonl")),
            &format!("b{i:02}"),
            "/repo/b",
            1_765_000_000 + (i as i64) * 60,
            &[(&format!("Session b{i:02}"), "结论：保留 B。")],
        );
    }

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![
            SourceConfig {
                agent: "codex".to_string(),
                root: src_a.to_string_lossy().to_string(),
            },
            SourceConfig {
                agent: "codex".to_string(),
                root: src_b.to_string_lossy().to_string(),
            },
        ],
        sources_only: true,
        ..Config::default()
    };
    cfg.save(Some(&cfg_path)).unwrap();
    let b1 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b1.sessions_total, 12);

    // 1. Unmount 11-session root: `build --force`, migration build, and MCP `engram_refresh(force=true)` must ALL refuse!
    let src_b_moved = dir.path().join("src_b_moved");
    fs::rename(&src_b, &src_b_moved).unwrap();

    let force_err = builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: true,
            quiet: true,
            allow_prune: false,
        },
    );
    assert!(
        force_err.is_err(),
        "build --force must refuse when a cached source is offline"
    );
    assert_eq!(
        Database::open_readonly(&kb)
            .unwrap()
            .count_sessions()
            .unwrap(),
        12
    );

    // Simulate legacy schema version -> automatic migration build must ALSO refuse!
    {
        let con = Connection::open(kb.join("_system").join("engram.db")).unwrap();
        con.execute(
            "UPDATE meta SET value = '1' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    }
    let mig_err = builder::run_build(&cfg, &kb, &BuildOptions::default());
    assert!(
        mig_err.is_err(),
        "migration build must refuse when a cached source is offline"
    );
    {
        let con = Connection::open(kb.join("_system").join("engram.db")).unwrap();
        con.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
            rusqlite::params![engram::db::SCHEMA_VERSION],
        )
        .unwrap();
    }

    // MCP `engram_refresh(force=true)` must refuse via JSON-RPC isError and keep 12 sessions!
    let bin = env!("CARGO_BIN_EXE_engram");
    let mut child = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"engram_refresh","arguments":{"force":true}}})
        )
        .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    let resp_line = stdout_str.lines().nth(1).unwrap();
    let resp: Value = serde_json::from_str(resp_line).unwrap();
    assert_eq!(resp["result"]["isError"], true);
    assert_eq!(
        Database::open_readonly(&kb)
            .unwrap()
            .count_sessions()
            .unwrap(),
        12
    );

    // Remount B, then delete 11 files (12 -> 1) -> force build refuses unless `--allow-prune`!
    fs::rename(&src_b_moved, &src_b).unwrap();
    for i in 1..=11 {
        fs::remove_file(src_b.join(format!("rollout-b{i:02}.jsonl"))).unwrap();
    }
    assert!(builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: true,
            quiet: true,
            allow_prune: false,
        },
    )
    .is_err());

    let pruned = builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: true,
            quiet: true,
            allow_prune: true,
        },
    )
    .unwrap();
    assert_eq!(pruned.sessions_deleted, 11);
    assert_eq!(pruned.sessions_total, 1);

    // 2. Small DB (4 -> 1), same-count ID churn (4 -> 4 all IDs replaced), and single multi-session ChatGPT shrink (12 -> 2)
    let small_src = dir.path().join("small_src");
    let small_kb = dir.path().join("small_kb");
    fs::create_dir_all(&small_src).unwrap();
    for i in 1..=4 {
        write_codex_jsonl(
            &small_src.join(format!("rollout-s{i}.jsonl")),
            &format!("s{i}"),
            "/repo/s",
            1_765_000_000 + i * 60,
            &[(&format!("Small {i}"), "结论：小库测试。")],
        );
    }
    let small_cfg = Config {
        kb_root: small_kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: small_src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    assert_eq!(
        builder::run_build(&small_cfg, &small_kb, &BuildOptions::default())
            .unwrap()
            .sessions_total,
        4
    );

    // 4 -> 1 trips breaker on incremental and force
    for i in 2..=4 {
        fs::remove_file(small_src.join(format!("rollout-s{i}.jsonl"))).unwrap();
    }
    let small_inc = builder::run_build(&small_cfg, &small_kb, &BuildOptions::default()).unwrap();
    assert_eq!(small_inc.sessions_total, 4);
    assert_eq!(small_inc.sessions_deleted, 0);
    assert!(builder::run_build(
        &small_cfg,
        &small_kb,
        &BuildOptions {
            force: true,
            quiet: true,
            allow_prune: false,
        },
    )
    .is_err());

    // Recreate s2..s4 with brand-new session IDs (same count 4, 100% ID churn!) -> trips breaker!
    for i in 2..=4 {
        write_codex_jsonl(
            &small_src.join(format!("rollout-s{i}.jsonl")),
            &format!("new-id-{i}"),
            "/repo/s",
            1_765_001_000 + i * 60,
            &[(&format!("New {i}"), "结论：ID 全换。")],
        );
    }
    // Also change s1's ID so all 4 IDs churn
    write_codex_jsonl(
        &small_src.join("rollout-s1.jsonl"),
        "new-id-1",
        "/repo/s",
        1_765_001_060,
        &[("New 1", "结论：ID 全换。")],
    );
    let churn_inc = builder::run_build(&small_cfg, &small_kb, &BuildOptions::default()).unwrap();
    assert_eq!(churn_inc.sessions_total, 4);
    assert_eq!(churn_inc.sessions_deleted, 0);

    // Single multi-session ChatGPT export shrinking from 12 -> 2 trips breaker!
    let cg_dir = dir.path().join("cg_src");
    let cg_kb = dir.path().join("cg_kb");
    fs::create_dir_all(&cg_dir).unwrap();
    let cg_file = cg_dir.join("conversations.json");
    let make_cg = |count: usize| -> String {
        let arr: Vec<Value> = (1..=count)
            .map(|i| {
                json!({
                    "id": format!("cg-{i:02}"),
                    "title": format!("ChatGPT {i}"),
                    "create_time": 1765000000.0 + i as f64 * 10.0,
                    "update_time": 1765000005.0 + i as f64 * 10.0,
                    "current_node": "n2",
                    "mapping": {
                        "n1": {"id":"n1","parent":null,"children":["n2"],"message":{"author":{"role":"user"},"create_time":1765000001.0,"content":{"parts":[format!("Prompt {i}")]}}},
                        "n2": {"id":"n2","parent":"n1","children":[],"message":{"author":{"role":"assistant"},"create_time":1765000005.0,"content":{"parts":[format!("结论：回复 {i}。")]}}}
                    }
                })
            })
            .collect();
        Value::Array(arr).to_string()
    };
    fs::write(&cg_file, make_cg(12)).unwrap();
    let cg_cfg = Config {
        kb_root: cg_kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "chatgpt".to_string(),
            root: cg_dir.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    assert_eq!(
        builder::run_build(&cg_cfg, &cg_kb, &BuildOptions::default())
            .unwrap()
            .sessions_total,
        12
    );
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&cg_file, make_cg(2)).unwrap();
    let cg_inc = builder::run_build(&cg_cfg, &cg_kb, &BuildOptions::default()).unwrap();
    assert_eq!(cg_inc.sessions_total, 12);
    assert_eq!(cg_inc.sessions_deleted, 0);
    assert!(builder::run_build(
        &cg_cfg,
        &cg_kb,
        &BuildOptions {
            force: true,
            quiet: true,
            allow_prune: false,
        },
    )
    .is_err());
    let cg_allow = builder::run_build(
        &cg_cfg,
        &cg_kb,
        &BuildOptions {
            force: false,
            quiet: true,
            allow_prune: true,
        },
    )
    .unwrap();
    assert_eq!(cg_allow.sessions_deleted, 10);
    assert_eq!(cg_allow.sessions_total, 2);
}

#[test]
fn v101_partial_jsonl_and_empty_truncation_preserve_archive_while_subagent_exclusions_work() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();

    let live_jsonl = src.join("rollout-live.jsonl");
    let valid_content = format!(
        "{}\n{}\n{}\n",
        json!({"type":"session_meta","timestamp":1765000000,"payload":{"session_id":"live-1","cwd":"/repo"}}),
        json!({"type":"response_item","timestamp":1765000001,"payload":{"type":"message","role":"user","content":"Check WAL"}}),
        json!({"type":"response_item","timestamp":1765000002,"payload":{"type":"message","role":"assistant","content":"结论：WAL 正常。"}})
    );
    fs::write(&live_jsonl, &valid_content).unwrap();

    let subagent_jsonl = src.join("rollout-subagent.jsonl");
    fs::write(
        &subagent_jsonl,
        format!(
            "{}\n{}\n",
            json!({"type":"session_meta","timestamp":1765000010,"payload":{"session_id":"sub-1","source":{"subagent":"helper"}}}),
            json!({"type":"response_item","timestamp":1765000011,"payload":{"type":"message","role":"user","content":"Subagent task"}})
        ),
    )
    .unwrap();

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };

    let b1 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b1.sessions_total, 1);
    assert_eq!(b1.files_failed, 0);

    // 1. Half-line partial JSONL write -> parse error, existing session & raw snapshot preserved!
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&live_jsonl, "{\"type\":\"session_meta\",\"payload\":").unwrap();
    let b2 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b2.files_failed, 1);
    assert_eq!(b2.sessions_deleted, 0);
    assert_eq!(b2.sessions_total, 1);

    // 2. Empty truncation (0 bytes) -> preserved with files_failed == 1 so next build retries!
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&live_jsonl, "").unwrap();
    let b3 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b3.files_failed, 1);
    assert_eq!(b3.sessions_deleted, 0);
    assert_eq!(b3.sessions_total, 1);

    // 3. Restore valid JSONL -> next build succeeds and recovers cleanly!
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&live_jsonl, &valid_content).unwrap();
    let b4 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b4.files_failed, 0);
    assert_eq!(b4.sessions_total, 1);
}

#[test]
fn v101_engram_config_env_missing_fails_tmp_preserves_user_drafts_lint_repairs_and_oversized() {
    let dir = TempDir::new().unwrap();
    let fake_home = dir.path().join("home");
    let default_codex = fake_home.join(".codex").join("sessions");
    fs::create_dir_all(&default_codex).unwrap();
    write_codex_jsonl(
        &default_codex.join("rollout-home1.jsonl"),
        "home1",
        "/repo/home",
        1_765_000_000,
        &[("Home session", "结论：不应被缺失 ENGRAM_CONFIG 静默收录。")],
    );

    let bin = env!("CARGO_BIN_EXE_engram");
    let missing_env_cfg = dir.path().join("missing-env-cfg.json");

    // 1. Missing ENGRAM_CONFIG must fail instead of falling back to default HOME discovery!
    let probe_missing = Command::new(bin)
        .env("HOME", &fake_home)
        .env("ENGRAM_CONFIG", &missing_env_cfg)
        .args(["probe", "--json"])
        .output()
        .unwrap();
    assert!(!probe_missing.status.success());

    let build_missing = Command::new(bin)
        .env("HOME", &fake_home)
        .env("ENGRAM_CONFIG", &missing_env_cfg)
        .args(["build", "--json"])
        .output()
        .unwrap();
    assert!(!build_missing.status.success());
    assert!(!fake_home.join("engram-kb").exists());

    // `init --no-build` with ENGRAM_CONFIG creates the new config file!
    let init_new_cfg = dir.path().join("created-via-env.json");
    let init_out = Command::new(bin)
        .env("HOME", &fake_home)
        .env("ENGRAM_CONFIG", &init_new_cfg)
        .args(["init", "--no-build", "--json"])
        .output()
        .unwrap();
    assert!(init_out.status.success());
    assert!(init_new_cfg.is_file());

    // 2. Strict tmp cleanup + lint reconciliation + targeted missing-wiki repair
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();
    for i in 1..=3 {
        write_codex_jsonl(
            &src.join(format!("rollout-w{i}.jsonl")),
            &format!("w{i}"),
            "/repo/wiki",
            1_765_000_000 + i * 60,
            &[(
                "TopicPageCheck Rust SQLite FTS5",
                "结论：验证 Wiki 缺失检测与无变更修复。",
            )],
        );
    }
    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();

    // User `.plan.tmp.md` must survive `run_build`, while `.stale.engram-tmp.12345` is cleaned up!
    let user_tmp = kb.join("wiki").join(".plan.tmp.md");
    let stale_engram_tmp = kb.join("wiki").join(".stale.engram-tmp.12345");
    fs::write(&user_tmp, "user draft").unwrap();
    fs::write(&stale_engram_tmp, "stale").unwrap();
    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert!(user_tmp.exists(), "must preserve non-engram temp drafts");
    assert!(
        !stale_engram_tmp.exists(),
        "must clean up stale engram-tmp files"
    );

    // Delete one generated wiki page -> `lint` must detect error (exit 6); normal `run_build` repairs it!
    let db_ro = Database::open_readonly(&kb).unwrap();
    let first_topic = db_ro.load_topics(true).unwrap().into_iter().next().unwrap();
    drop(db_ro);
    let missing_wiki = kb.join(&first_topic.file_path);
    fs::remove_file(&missing_wiki).unwrap();
    let cfg_path = dir.path().join("kb_cfg.json");
    cfg.save(Some(&cfg_path)).unwrap();
    let lint_missing_wiki = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap(), "lint", "--json"])
        .output()
        .unwrap();
    assert_eq!(lint_missing_wiki.status.code(), Some(6));

    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert!(
        missing_wiki.exists(),
        "normal incremental build must repair missing wiki page"
    );
    assert!(read_topic_page(&kb, &first_topic.slug, None, true, 2000).is_ok());
    assert_eq!(builder::run_lint(&kb).unwrap().structural_errors, 0);

    // Remove `engram.db` while manifest/raw remain -> `lint` must report structural error (exit 6)!
    let db_path = kb.join("_system").join("engram.db");
    fs::remove_file(&db_path).unwrap();
    let lint_no_db = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap(), "lint", "--json"])
        .output()
        .unwrap();
    assert_eq!(lint_no_db.status.code(), Some(6));

    // 3. Oversized explicit ChatGPT export (32 MiB + 1 byte) -> `probe` warns & fails, `run_build` errors!
    let big_src = dir.path().join("big_src");
    let big_kb = dir.path().join("big_kb");
    let big_cfg_path = dir.path().join("big_cfg.json");
    fs::create_dir_all(&big_src).unwrap();
    let big_json = big_src.join("conversations.json");
    {
        let mut f = fs::File::create(&big_json).unwrap();
        let body = json!([{
            "id": "big-1",
            "title": "Big export",
            "create_time": 1765000000.0,
            "update_time": 1765000010.0,
            "current_node": "n2",
            "mapping": {
                "n1": {"id":"n1","parent":null,"children":["n2"],"message":{"author":{"role":"user"},"create_time":1765000001.0,"content":{"parts":["Big prompt"]}}},
                "n2": {"id":"n2","parent":"n1","children":[],"message":{"author":{"role":"assistant"},"create_time":1765000005.0,"content":{"parts":["结论：超大文件测试。"]}}}
            }
        }])
        .to_string();
        f.write_all(body.as_bytes()).unwrap();
        let target_len = 32 * 1024 * 1024 + 1;
        let pad_len = target_len - body.len();
        let chunk = vec![b' '; 65536];
        let mut rem = pad_len;
        while rem > 0 {
            let take = rem.min(chunk.len());
            f.write_all(&chunk[..take]).unwrap();
            rem -= take;
        }
    }
    let big_cfg = Config {
        kb_root: big_kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "chatgpt".to_string(),
            root: big_src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    big_cfg.save(Some(&big_cfg_path)).unwrap();

    let probe_big = Command::new(bin)
        .args([
            "--config",
            big_cfg_path.to_str().unwrap(),
            "probe",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        !probe_big.status.success(),
        "probe must fail when explicit source is entirely skipped"
    );
    let pb_json: Value = serde_json::from_slice(&probe_big.stdout).unwrap();
    assert_eq!(pb_json["skipped_files"].as_array().unwrap().len(), 1);
    assert!(builder::run_build(&big_cfg, &big_kb, &BuildOptions::default()).is_err());
}

#[test]
fn v101_deleting_empty_or_subagent_files_does_not_trip_circuit_breaker() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();

    for i in 1..=3 {
        write_codex_jsonl(
            &src.join(format!("rollout-valid-{i}.jsonl")),
            &format!("valid-{i}"),
            "/repo/valid",
            1_765_000_000 + i * 60,
            &[(&format!("Valid session {i}"), "结论：有效会话。")],
        );
    }
    for i in 1..=20 {
        fs::write(
            src.join(format!("rollout-subagent-{i:02}.jsonl")),
            format!(
                "{}\n{}\n",
                json!({"type":"session_meta","timestamp":1765001000 + i,"payload":{"session_id":format!("sub-{i}"),"source":{"subagent":"helper"}}}),
                json!({"type":"response_item","timestamp":1765001001 + i,"payload":{"type":"message","role":"user","content":"Subagent work"}})
            ),
        )
        .unwrap();
    }

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    let b1 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b1.sessions_total, 3);
    assert_eq!(b1.files_total, 23);

    // Delete all 20 subagent files (87% of cached files, 0 archived sessions affected).
    for i in 1..=20 {
        fs::remove_file(src.join(format!("rollout-subagent-{i:02}.jsonl"))).unwrap();
    }

    let b_inc = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b_inc.sessions_total, 3);
    assert_eq!(b_inc.sessions_deleted, 0);

    let b_force = builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: true,
            quiet: true,
            allow_prune: false,
        },
    )
    .unwrap();
    assert_eq!(b_force.sessions_total, 3);
    assert_eq!(b_force.sessions_deleted, 0);
}

#[test]
fn v110_truly_incremental_wiki_preserves_unrelated_pages_and_same_length_content_hash() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();

    // Build 4 distinct topic clusters (3 sessions each -> 4 separate topic pages).
    let topics = ["rustasync", "sqlitewal", "k8singress", "reactquery"];
    for (ti, tok) in topics.iter().enumerate() {
        for j in 0..3 {
            let sid = format!("t{ti}-{j}");
            write_codex_jsonl(
                &src.join(format!("rollout-{sid}.jsonl")),
                &sid,
                &format!("/repo/{tok}"),
                1_765_000_000 + (ti as i64) * 1000 + (j as i64) * 60,
                &[(
                    &format!("Deep dive {tok} architecture"),
                    "结论：InitialBodyToken_AAAA 正常。",
                )],
            );
        }
    }

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    let b1 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b1.sessions_total, 12);
    assert!(b1.topic_pages >= 4);

    let db1 = Database::open_readonly(&kb).unwrap();
    let old_hash = db1
        .get_session_by_id_or_prefix("t0-0")
        .unwrap()
        .unwrap()
        .content_hash;
    let all_topics = db1.load_topics(false).unwrap();
    drop(db1);

    let mut mtimes_before = Vec::new();
    for t in &all_topics {
        let m = fs::metadata(kb.join(&t.file_path))
            .unwrap()
            .modified()
            .unwrap();
        mtimes_before.push((t.slug.clone(), kb.join(&t.file_path), m));
    }

    // Sleep so filesystem mtime granularity (even 1s/10ms) clearly distinguishes rewritten files.
    std::thread::sleep(std::time::Duration::from_millis(50));

    // Make a SAME-LENGTH edit to only `t0-0` assistant reply!
    write_codex_jsonl(
        &src.join("rollout-t0-0.jsonl"),
        "t0-0",
        "/repo/rustasync",
        1_765_000_000,
        &[(
            "Deep dive rustasync architecture",
            "结论：UpdatedBodyToken_BBBB 正常。",
        )],
    );

    let b2 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b2.files_parsed, 1);
    assert_eq!(b2.files_skipped_cached, 11);

    let db2 = Database::open_readonly(&kb).unwrap();
    let new_hash = db2
        .get_session_by_id_or_prefix("t0-0")
        .unwrap()
        .unwrap()
        .content_hash;
    assert_ne!(
        old_hash, new_hash,
        "same-length body edit must invalidate content_hash"
    );

    let mut preserved = 0usize;
    for (_slug, path, before) in &mtimes_before {
        let after = fs::metadata(path).unwrap().modified().unwrap();
        if after == *before {
            preserved += 1;
        }
    }
    assert!(
        preserved >= mtimes_before.len() / 2,
        "expected unrelated topic pages to NOT be rewritten (preserved {preserved}/{})",
        mtimes_before.len()
    );
}

#[test]
fn v110_parser_version_upgrade_and_codex_dual_source_subagent_unification() {
    let dir = TempDir::new().unwrap();
    let codex_jsonl_dir = dir.path().join("codex_sessions");
    let codex_db_dir = dir.path().join("codex_db");
    let agy_dir = dir.path().join("agy_brain");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&codex_jsonl_dir).unwrap();
    fs::create_dir_all(&codex_db_dir).unwrap();
    let agy_conv = agy_dir
        .join("conv-agy-keep")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&agy_conv).unwrap();

    fs::write(
        agy_conv.join("transcript.jsonl"),
        format!(
            "{}\n{}\n",
            json!({"type":"USER_INPUT","created_at":1765000000,"content":"Keep AGY cached"}),
            json!({"type":"PLANNER_RESPONSE","created_at":1765000005,"content":"结论：Antigravity 保持缓存。"})
        ),
    )
    .unwrap();

    // Parent thread in BOTH Codex JSONL & Codex SQLite, plus subagent thread in BOTH!
    write_codex_jsonl(
        &codex_jsonl_dir.join("rollout-parent-1.jsonl"),
        "parent-1",
        "/repo/main",
        1_765_000_010,
        &[("Parent prompt", "结论：保留父会话。")],
    );
    write_codex_sqlite(
        &codex_db_dir,
        "parent-1",
        "Parent SQLite",
        "/repo/main",
        &[("userMessage", "Parent prompt")],
    );

    let sub_jsonl = codex_jsonl_dir.join("rollout-sub-dual.jsonl");
    fs::write(
        &sub_jsonl,
        format!(
            "{}\n{}\n",
            json!({"type":"session_meta","timestamp":1765000020,"payload":{"session_id":"sub-dual","source":{"subagent":"worker"}}}),
            json!({"type":"response_item","timestamp":1765000021,"payload":{"type":"message","role":"user","content":"Subagent dual task"}})
        ),
    )
    .unwrap();
    write_codex_sqlite(
        &codex_db_dir,
        "sub-dual",
        "Subagent SQLite leak",
        "/repo/main",
        &[
            ("userMessage", "Subagent dual task"),
            ("agentMessage", "结论：不应从 SQLite 收录子代理。"),
        ],
    );

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![
            SourceConfig {
                agent: "antigravity".to_string(),
                root: agy_dir.to_string_lossy().to_string(),
            },
            SourceConfig {
                agent: "codex".to_string(),
                root: codex_jsonl_dir.to_string_lossy().to_string(),
            },
            SourceConfig {
                agent: "codex".to_string(),
                root: codex_db_dir
                    .join("thread_history_1.sqlite")
                    .to_string_lossy()
                    .to_string(),
            },
        ],
        sources_only: true,
        ..Config::default()
    };

    // 1. Fresh build must exclude `codex:sub-dual` across BOTH JSONL and SQLite!
    let b1 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(
        b1.sessions_total, 2,
        "only agy + codex parent should remain"
    );
    let db1 = Database::open_readonly(&kb).unwrap();
    assert!(db1
        .get_session_by_id_or_prefix("codex:sub-dual")
        .unwrap()
        .is_none());
    drop(db1);

    // 2. Simulate an older parser_ver = 1 on `sub_jsonl` with an erroneously archived `codex:sub-dual`
    //    while `agy` stays at current parser_ver -> normal incremental build must re-parse ONLY `sub_jsonl`,
    //    keep `agy` cache-skipped, and delete `codex:sub-dual`!
    {
        let con = Connection::open(kb.join("_system").join("engram.db")).unwrap();
        con.execute(
            "UPDATE file_cache SET parser_ver = 1, excluded_ids = '[]', session_ids = '[\"codex:sub-dual\"]' WHERE path = ?1",
            rusqlite::params![sub_jsonl.to_string_lossy().to_string()],
        )
        .unwrap();
        con.execute(
            "INSERT INTO sessions (
                canonical_id, id, agent, title, title_src, cwd, start_ts, end_ts, msgs, raw_chars, tokens,
                source_path, raw_md_path, prompts_json, asst_tail_json, conclusions_json,
                artifacts_json, tags_json, entities_json, wiki_pages_json, content_hash
             ) VALUES (
                'codex:sub-dual', 'sub-dual', 'codex', 'Old Subagent', 'agent', '/repo/main',
                1765000020, 1765000021, 1, 10, 5, ?1, 'raw/2025-12/s-dummy.md',
                '[\"Subagent\"]', '[]', '[]', '[]', '[]', '[]', '[]', 'dummyhash'
             )",
            rusqlite::params![sub_jsonl.to_string_lossy().to_string()],
        )
        .unwrap();
    }

    let b2 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(
        b2.files_parsed, 1,
        "only outdated parser_ver file should re-parse"
    );
    assert!(b2.files_skipped_cached >= 3, "other files must stay cached");
    assert_eq!(b2.sessions_total, 2);
    let db2 = Database::open_readonly(&kb).unwrap();
    assert!(db2
        .get_session_by_id_or_prefix("codex:sub-dual")
        .unwrap()
        .is_none());
    drop(db2);

    // Replacing the exclusion file must re-evaluate its former IDs, just like removal.
    write_codex_jsonl(
        &sub_jsonl,
        "replacement",
        "/repo/main",
        1_765_000_300,
        &[("Replacement user session", "结论：新的会话。")],
    );
    let incremental = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(incremental.files_parsed, 1);
    let rebuilt =
        builder::run_build(&cfg, &dir.path().join("fresh"), &BuildOptions::default()).unwrap();
    assert_eq!(incremental.sessions_total, rebuilt.sessions_total);
    assert_eq!(incremental.sessions_total, 4);
}

#[test]
fn v110_atomic_staging_failure_preserves_live_files_and_read_guard_blocks_mixed_reads() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();

    let sess_file = src.join("rollout-s1.jsonl");
    write_codex_jsonl(
        &sess_file,
        "s1",
        "/repo/atom",
        1_765_000_000,
        &[("Old Title V1", "结论：Old Body V1。")],
    );

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();

    // Update session to V2 AND introduce a corrupt file so `build --force` fails during staging!
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_codex_jsonl(
        &sess_file,
        "s1",
        "/repo/atom",
        1_765_000_100,
        &[("New Title V2", "结论：New Body V2。")],
    );
    let corrupt_file = src.join("rollout-bad.jsonl");
    fs::write(&corrupt_file, "{\"type\":\"session_meta\",\"payload\":").unwrap();

    let failed = builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: true,
            quiet: true,
            allow_prune: false,
        },
    );
    assert!(failed.is_err());
    assert!(
        !kb.join("_system").join("staging").exists(),
        "staging dir must be cleaned up on failure"
    );

    // Live DB AND live raw/ snapshot must BOTH remain at V1 (no mixed DB + Markdown)!
    let shown_v1 = show_session(&kb, "codex:s1", "full", 4000)
        .unwrap()
        .unwrap();
    assert!(shown_v1.contains("Old Body V1"));
    assert!(!shown_v1.contains("New Body V2"));
    let db = Database::open_readonly(&kb).unwrap();
    assert!(db
        .get_session_by_id_or_prefix("codex:s1")
        .unwrap()
        .unwrap()
        .title
        .contains("Old Title V1"));
    drop(db);

    // Clean corrupt file, then simulate interrupted build via `build.intent` -> read paths must refuse!
    fs::remove_file(&corrupt_file).unwrap();
    fs::write(kb.join("_system").join("build.intent"), "pid=99999\n").unwrap();
    assert!(recall::run_search(
        &cfg,
        &kb,
        &SearchOptions {
            query: "Old".to_string(),
            force_gate: true,
            ..SearchOptions::default()
        }
    )
    .is_err());
    assert!(show_session(&kb, "codex:s1", "summary", 2000).is_err());
    assert!(builder::run_lint(&kb).unwrap().structural_errors >= 1);

    // Incremental build repairs interrupted build cleanly so reads succeed with V2!
    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    let shown_v2 = show_session(&kb, "codex:s1", "full", 4000)
        .unwrap()
        .unwrap();
    assert!(shown_v2.contains("New Body V2"));
}

#[test]
fn older_jieba_index_rebuilds_once_without_reparsing_sources() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();
    write_codex_jsonl(
        &src.join("rollout-dict.jsonl"),
        "dict",
        "/repo/dict",
        1_765_000_000,
        &[("确认中文分词结果。", "结论：保留原文。")],
    );
    let cfg = Config {
        kb_root: kb.to_string_lossy().into_owned(),
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: src.to_string_lossy().into_owned(),
        }],
        sources_only: true,
        ..Config::default()
    };
    let build = || builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(build().sessions_total, 1);
    // jieba-rs 0.7, index rules 3, no user dictionary.
    let old = "3e131aa812885582";
    {
        let db = Database::open(&kb).unwrap();
        db.set_meta("tokenizer_fingerprint", old).unwrap();
        db.conn
            .execute("UPDATE session_cluster_terms SET tok_fp=?1", [old])
            .unwrap();
    }
    assert!(builder::has_unindexed_changes(&cfg, &kb).unwrap());
    let refreshed = build();
    assert_eq!(refreshed.files_parsed, 0);
    assert_eq!(refreshed.sessions_upserted, 1);
    let cached = Database::open_readonly(&kb)
        .unwrap()
        .load_session_cluster_terms()
        .unwrap();
    assert_eq!(cached["codex:dict"].tok_fp, cfg.tokenizer_fingerprint());
    assert!(!builder::has_unindexed_changes(&cfg, &kb).unwrap());
    assert_eq!(build().sessions_upserted, 0);
}

#[test]
fn v110_config_only_change_reuses_cleaned_source_records() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();

    for i in 1..=4 {
        write_codex_jsonl(
            &src.join(format!("rollout-c{i}.jsonl")),
            &format!("c{i}"),
            "/repo/cfg",
            1_765_000_000 + i * 60,
            &[(
                &format!("Config reuse rust sqlite {i}"),
                "结论：配置变更复用。",
            )],
        );
    }

    let mut cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    let b1 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b1.files_parsed, 4);
    assert_eq!(b1.sessions_total, 4);

    // Change clustering config -> `files_parsed` must be 0 (reuses cached `source_records`!).
    cfg.clustering.max_topics = 10;
    let b2 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b2.files_parsed, 0);
    assert_eq!(b2.files_skipped_cached, 4);
    assert_eq!(b2.sessions_total, 4);
    assert_eq!(b2.sessions_upserted, 0);
    cfg.gate.min_sessions = 99;
    cfg.synonyms
        .push(vec!["exampleterm".into(), "examplealias".into()]);
    let views = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(views.sessions_upserted, 0);
    assert_eq!(views.gate.thresholds.min_sessions, 99);
    let db = Database::open_readonly(&kb).unwrap();
    assert_eq!(
        db.get_meta("pipeline_fingerprint").unwrap(),
        Some(cfg.pipeline_fingerprint())
    );
    drop(db);

    fs::remove_file(kb.join("_system/graph.json")).unwrap();
    let repaired = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(repaired.sessions_upserted, 0);
    assert!(kb.join("_system/graph.json").is_file());
    fs::remove_file(kb.join("_system/manifest.json")).unwrap();
    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert!(kb.join("_system/manifest.json").is_file());

    cfg.domain_words.push("自定义词表".into());
    let retokenized = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(retokenized.files_parsed, 0);
    assert_eq!(retokenized.sessions_upserted, 4);
}

#[test]
fn v120_long_body_chunked_search_exact_snippet_and_full_show_recovery() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();

    let head_pad = "前段初始化上下文与无关日志内容。".repeat(900);
    let tail_pad = "后段收尾构建与验证测试说明内容。".repeat(900);
    let needle = "lunarmiddleanchor";
    // The Turkish dotted I grows by a code point when lowercased.
    let prefix = format!("{head_pad}\nİ 段落定位 ");
    let giant_body = format!("{prefix}{needle} 出现在长对话正文中段。\n{tail_pad}");
    assert!(giant_body.chars().count() > 26_000);

    write_codex_jsonl(
        &src.join("rollout-long1.jsonl"),
        "long1",
        "/repo/long",
        1_766_000_000,
        &[("请分析超长会话中段根因", &giant_body)],
    );

    let cfg = Config {
        synonyms: vec![vec!["moonalias".into(), needle.into()]],
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    let build = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(build.sessions_total, 1);

    let db = Database::open_readonly(&kb).unwrap();
    let rows: (i64, i64) = db
        .conn
        .query_row(
            "SELECT count(*), count(c.chunk_id) FROM sessions_fts
         LEFT JOIN session_chunks c ON c.chunk_id = -sessions_fts.rowid
         WHERE sessions_fts MATCH ?1",
            [needle],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rows, (1, 1), "only a middle chunk may match this marker");
    drop(db);
    // Search hits middle chunk (>12k chars from start & end) and localizes snippet + match_location.
    let (hits, _, _) = recall::run_search(
        &cfg,
        &kb,
        &SearchOptions {
            query: needle.to_string(),
            limit: 5,
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].tier, 3,
        "a substring fallback cannot prove FTS coverage"
    );
    assert!(hits[0]
        .snippet
        .contains("lunarmiddleanchor 出现在长对话正文中段"));
    assert!(hits[0].matched_terms.iter().any(|t| t == needle));
    let loc = format!("assistant #0 @ char {}", prefix.chars().count());
    assert_eq!(hits[0].match_location.as_ref(), Some(&loc));

    // Truncated raw snapshot includes note pointing to `source_records` / `--mode full`.
    let raw_md = fs::read_to_string(kb.join(&hits[0].raw_path)).unwrap();
    assert!(raw_md.contains("source_records"));

    // Unlimited full mode recovers full middle text from `source_records`.
    let full = show_session(&kb, "codex:long1", "full", usize::MAX / 4)
        .unwrap()
        .unwrap();
    assert!(full.contains(needle));

    // Query-focused full mode surfaces matching turn within small token budget.
    let focused = show_session_with_query(&kb, "codex:long1", "full", Some(needle), 350)
        .unwrap()
        .unwrap();
    assert!(focused.contains("lunarmiddleanchor 出现在长对话正文中段"));
    assert!(focused.contains(&loc));
    assert!(est_tokens(&focused) <= 350);

    let mcp = engram::mcp::handle_rpc(
        &cfg,
        &kb,
        "tools/call",
        &json!({
            "name": "engram_show", "arguments": {
                "session_id":"codex:long1","mode":"full", "query":"moonalias",
                "max_tokens":100,"force_gate":true
            }
        }),
    )
    .unwrap();
    let excerpt = mcp["content"][0]["text"].as_str().unwrap();
    assert!(
        excerpt.contains(&loc) && excerpt.contains("lunarmiddleanchor 出现在长对话正文中段"),
        "{excerpt}"
    );
    assert!(est_tokens(excerpt) <= 100);

    // Replacing a long answer with a short one must also remove its stale FTS rows.
    write_codex_jsonl(
        &src.join("rollout-long1.jsonl"),
        "long1",
        "/repo/long",
        1_766_000_100,
        &[("这次只有短正文", "已经替换")],
    );
    let updated = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(updated.sessions_upserted, 1);
    let db = Database::open_readonly(&kb).unwrap();
    let stale: i64 = db.conn.query_row(
        "SELECT (SELECT count(*) FROM session_chunks) + (SELECT count(*) FROM sessions_fts WHERE rowid < 0)",
        [], |r| r.get(0)).unwrap();
    assert_eq!(
        stale, 0,
        "short answers should not duplicate the weighted index"
    );
    drop(db);
    let lint = builder::run_lint(&kb).unwrap();
    assert_eq!(lint.leak_count, 0);
    assert_eq!(lint.structural_errors, 0);
    assert_eq!(lint.io_errors, 0);
}

#[test]
fn v120_pagination_is_consistent_without_duplicates_or_omissions() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();

    // Create 150 sessions across two workspaces where older sessions match multiple times (higher BM25)
    // so Rust reranking reorders beyond the old `LIMIT 120` SQL candidate pool!
    for i in 0..150 {
        let older_boost = if i < 20 {
            "PaginationAnchor PaginationAnchor PaginationAnchor"
        } else {
            "PaginationAnchor"
        };
        let cwd = if i < 20 { "/repo/alpha" } else { "/repo/beta" };
        write_codex_jsonl(
            &src.join(format!("rollout-p{i:03}.jsonl")),
            &format!("p{i:03}"),
            cwd,
            1_766_100_000,
            &[(
                &format!("Pagination check {older_boost} case"),
                &format!("结论：{older_boost} 结果记录。"),
            )],
        );
    }

    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();

    let (page1, _, _) = recall::run_search(
        &cfg,
        &kb,
        &SearchOptions {
            query: "PaginationAnchor".to_string(),
            cwd: Some("/repo/alpha".to_string()),
            limit: 10,
            offset: 0,
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap();
    let (page2, _, _) = recall::run_search(
        &cfg,
        &kb,
        &SearchOptions {
            query: "PaginationAnchor".to_string(),
            cwd: Some("/repo/alpha".to_string()),
            limit: 10,
            offset: 10,
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap();
    let (combined, _, _) = recall::run_search(
        &cfg,
        &kb,
        &SearchOptions {
            query: "PaginationAnchor".to_string(),
            cwd: Some("/repo/alpha".to_string()),
            limit: 20,
            offset: 0,
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap();

    let paged_ids: Vec<&str> = page1
        .iter()
        .chain(page2.iter())
        .map(|h| h.canonical_id.as_str())
        .collect();
    let combined_ids: Vec<&str> = combined.iter().map(|h| h.canonical_id.as_str()).collect();
    assert_eq!(paged_ids.len(), 20);
    assert_eq!(paged_ids, combined_ids);

    let unique: std::collections::HashSet<&str> = paged_ids.iter().copied().collect();
    assert_eq!(unique.len(), 20);

    // Insert the lexicographically first of 131 tied hits last. A top-120 candidate
    // cap used to omit it on page 1 and duplicate another ID on page 2.
    write_codex_jsonl(
        &src.join("rollout-late.jsonl"),
        "late",
        "/repo/beta",
        1_766_100_000,
        &[(
            "Pagination check PaginationAnchor case",
            "结论：PaginationAnchor 结果记录。",
        )],
    );
    builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    let mut ids = Vec::new();
    for offset in (0..140).step_by(10) {
        let (hits, _, _) = recall::run_search(
            &cfg,
            &kb,
            &SearchOptions {
                query: "PaginationAnchor".into(),
                cwd: Some("/repo/beta".into()),
                limit: 10,
                offset,
                ..SearchOptions::default()
            },
        )
        .unwrap();
        ids.extend(hits.into_iter().map(|h| h.id));
    }
    let expected: Vec<String> = std::iter::once("late".to_string())
        .chain((20..150).map(|i| format!("p{i:03}")))
        .collect();
    assert_eq!(ids, expected);
}

#[test]
fn v120_dormant_auto_wake_missing_gate_fail_closed_topic_filter_and_strict_small_budget() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    let empty_kb = dir.path().join("uninit_kb");
    let cfg_path = dir.path().join("config.json");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&empty_kb).unwrap();

    // Uninitialized KB fails closed cleanly.
    assert!(matches!(
        check_gate(&empty_kb, false),
        GateCheck::Uninitialized(_)
    ));

    // Seed 1 session -> gate starts dormant, and zero-change check stays dormant without rebuild.
    write_codex_jsonl(
        &src.join("rollout-w00.jsonl"),
        "w00",
        "/repo/wake",
        1_766_200_000,
        &[(
            "RustAutoWakeToken initial session",
            "结论：初始休眠会话，用于验证自动唤醒。\n踩坑：初始语料不足。",
        )],
    );
    let cfg = Config {
        kb_root: kb.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.to_string_lossy().to_string(),
        }],
        sources_only: true,
        gate: GateConfig {
            min_sessions: 10,
            min_compression: 0.0,
            min_payoff: 0.0,
            ..GateConfig::default()
        },
        ..Config::default()
    };
    cfg.save(Some(&cfg_path)).unwrap();
    let b1 = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(b1.gate.status, "dormant");
    let (gc0, woken0) = check_gate_with_auto_wake(&cfg, &kb, false);
    assert!(matches!(gc0, GateCheck::Dormant(_)));
    assert!(!woken0);

    // Add 15 more sessions with long conclusions on `rust` -> exceeds gate threshold & makes topic page large.
    for i in 1..=15 {
        let mut conclusions = String::new();
        for j in 0..4 {
            conclusions.push_str(&format!(
                "结论：rust sqlite 架构优化方案 第{i}-{j}条，包含详细权衡描述与性能校验细节用于超过摘要阈值 {}。\n",
                // The topic page includes only the 36 most recent conclusions.
                if i == 15 && j == 0 {
                    "RustAutoWakeToken"
                } else {
                    "StandardDetail"
                }
            ));
        }
        write_codex_jsonl(
            &src.join(format!("rollout-w{i:02}.jsonl")),
            &format!("w{i:02}"),
            "/repo/wake",
            1_766_200_000 + i * 60,
            &[(
                &format!("Rust sqlite architecture wake test {i}"),
                &conclusions,
            )],
        );
    }
    assert!(builder::has_unindexed_changes(&cfg, &kb).unwrap());

    // Real CLI search auto-wakes dormant gate cleanly without separate manual build!
    let bin = env!("CARGO_BIN_EXE_engram");
    let search_out = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--kb",
            kb.to_str().unwrap(),
            "search",
            "RustAutoWakeToken",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        search_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&search_out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&search_out.stdout).unwrap();
    assert!(!parsed["hits"].as_array().unwrap().is_empty());
    assert_eq!(load_gate(&kb).unwrap().status, "active");

    // Strict small `--max-tokens 40` CLI budget is honored without lower-bound clamp-up!
    let show_small = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--kb",
            kb.to_str().unwrap(),
            "show",
            "codex:w01",
            "--mode",
            "full",
            "--max-tokens",
            "40",
        ])
        .output()
        .unwrap();
    assert!(show_small.status.success());
    let small_txt = String::from_utf8(show_small.stdout).unwrap();
    assert!(
        est_tokens(&small_txt) <= 40,
        "expected <= 40 est tokens, got {}:\n{}",
        est_tokens(&small_txt),
        small_txt
    );

    // Multi-term `read_topic_page` filter: force non-page `either` hint and verify headings are not false body matches!
    {
        let db_conn = Connection::open(kb.join("_system").join("engram.db")).unwrap();
        db_conn
            .execute(
                "UPDATE topic_pages SET read_hint = 'either' WHERE slug = 'rust'",
                [],
            )
            .unwrap();
    }
    let (_, or_fallback) = read_topic_page(
        &kb,
        "rust",
        Some("RustAutoWakeToken NonExistentZzz999"),
        false,
        2000,
    )
    .unwrap()
    .unwrap();
    assert!(
        or_fallback.contains("RustAutoWakeToken"),
        "expected AND->OR fallback to match body line: {or_fallback}"
    );
    let (_, zero_hit_filter) = read_topic_page(
        &kb,
        "rust",
        Some("NeverMatchOne NeverMatchTwo"),
        false,
        2000,
    )
    .unwrap()
    .unwrap();
    assert!(
        !zero_hit_filter.contains("\n## "),
        "headings alone must not count as body filter hits: {zero_hit_filter}"
    );

    // Missing or corrupt `gate.json` (when DB exists) fails closed with `GateCheck::Corrupt` and exit code 6!
    let gate_file = kb.join("_system").join("gate.json");
    fs::remove_file(&gate_file).unwrap();
    assert!(matches!(check_gate(&kb, false), GateCheck::Corrupt(_)));
    let missing_cli = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--kb",
            kb.to_str().unwrap(),
            "search",
            "RustAutoWakeToken",
        ])
        .output()
        .unwrap();
    assert_eq!(missing_cli.status.code(), Some(6));

    fs::write(&gate_file, "{corrupt json").unwrap();
    assert!(matches!(check_gate(&kb, false), GateCheck::Corrupt(_)));
    let corrupt_cli = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--kb",
            kb.to_str().unwrap(),
            "search",
            "RustAutoWakeToken",
        ])
        .output()
        .unwrap();
    assert_eq!(corrupt_cli.status.code(), Some(6));

    let restored = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    let mut bad = serde_json::to_value(&restored.gate).unwrap();
    bad["status"] = json!("unknown");
    fs::write(&gate_file, bad.to_string()).unwrap();
    assert!(matches!(check_gate(&kb, true), GateCheck::Corrupt(_)));
    assert!(builder::run_lint(&kb).unwrap().structural_errors > 0);
    let repaired = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(repaired.sessions_upserted, 0);
    assert!(matches!(check_gate(&kb, false), GateCheck::Allowed));
    fs::create_dir_all(empty_kb.join("_system")).unwrap();
    fs::copy(gate_file, empty_kb.join("_system/gate.json")).unwrap();
    assert!(matches!(check_gate(&empty_kb, true), GateCheck::Corrupt(_)));
}

#[test]
fn v120_status_is_read_only_and_auto_wake_uses_the_batch_refresh_limit() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let kb = dir.path().join("kb");
    fs::create_dir_all(&src).unwrap();
    let cfg = Config {
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: src.to_string_lossy().into_owned(),
        }],
        sources_only: true,
        gate: GateConfig {
            min_sessions: 2,
            min_compression: 0.0,
            min_payoff: 0.0,
            ..Default::default()
        },
        ..Config::default()
    };
    write_codex_jsonl(
        &src.join("rollout-first.jsonl"),
        "first",
        "/repo/test",
        1_766_600_000,
        &[("initial", "answer")],
    );
    let init = builder::run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(init.gate.status, "dormant");
    write_codex_jsonl(
        &src.join("rollout-new.jsonl"),
        "new",
        "/repo/test",
        1_766_600_100,
        &[("late", "awakenmarker new answer")],
    );

    let status =
        engram::mcp::handle_rpc(&cfg, &kb, "tools/call", &json!({"name":"engram_status"})).unwrap();
    let info: Value = serde_json::from_str(status["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(info["has_unindexed_changes"], true);
    assert_eq!(info["stats"]["sessions"], 1);
    assert!(info["wake_hint"].is_string());
    assert_eq!(load_gate(&kb).unwrap().status, "dormant");

    let batch = json!([
        {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"engram_search","arguments":{"query":"awakenmarker"}}},
        {"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"engram_refresh"}},
        {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"engram_search","arguments":{"query":"awakenmarker","offset":501}}}
    ]);
    let result = engram::mcp::process_json_line(&cfg, &kb, &batch.to_string(), &mut true).unwrap();
    assert_eq!(result[0]["result"]["isError"], false);
    assert!(result[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("new answer"));
    assert_eq!(result[1]["result"]["isError"], true);
    assert!(result[1]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("rate-limited"));
    assert_eq!(result[2]["error"]["code"], -32602);
    assert_eq!(load_gate(&kb).unwrap().status, "active");
    assert!(!builder::has_unindexed_changes(&cfg, &kb).unwrap());
}

#[test]
fn v120_retrieval_quality_eval_suite() {
    let bin = env!("CARGO_BIN_EXE_engram");
    // Session 120 has a version number matching only the numeric part of the
    // long-body marker. A full identifier must outrank this partial match.
    for (sessions, expected) in [("1", "1/1"), ("122", "5/5")] {
        let out = Command::new(bin)
            .args(["bench", "--sessions", sessions])
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            out.status.success(),
            "bench --sessions {sessions}: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stdout.contains(&format!("检索质量评测：Top-5 命中率 {expected}")),
            "stdout:\n{stdout}"
        );
        assert!(stdout.contains("长正文分块定位=true"), "stdout:\n{stdout}");
        assert!(stdout.contains("full原文恢复=true"), "stdout:\n{stdout}");
        assert!(stdout.contains("分页一致=true"), "stdout:\n{stdout}");
    }
}
