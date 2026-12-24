use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use engram::inspect::Check;
use engram::memory::{self, Action, DecayType, Draft, Kind, Source};
use engram::recall::{run_search, SearchOptions};
use serde_json::{json, Value};
use std::{fs, path::PathBuf, process::Command};
use tempfile::TempDir;

struct Archive {
    dir: TempDir,
    cfg: Config,
    kb: PathBuf,
}

impl Archive {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let kb = root.join("kb");
        let project = root.join("reader");
        let other = root.join("reader-old");
        let src = root.join("codex");
        for folder in [&project, &other, &src] {
            fs::create_dir(folder).unwrap();
        }
        let cfg: Config = serde_json::from_value(json!({
            "kb_root":kb, "sources_only":true,
            "sources":[{"agent":"codex","root":src}],
            "workspace_aliases":{"reader":[project],"other":[other],"both":[project,other]}
        }))
        .unwrap();
        cfg.save(Some(&root.join("config.json"))).unwrap();
        let meta = json!({"type":"session_meta","timestamp":1765000000,
            "payload":{"id":"health","cwd":project}});
        let user = json!({"type":"event_msg","timestamp":1765000001,
            "payload":{"type":"user_message","message":"AtlasCache 默认关闭。"}});
        fs::write(
            src.join("rollout-health.jsonl"),
            format!("{meta}\n{user}\n"),
        )
        .unwrap();
        let build = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
        assert_eq!(build.sessions_total, 1);
        Self { dir, cfg, kb }
    }

    fn add(&self, key: &str, text: &str) -> String {
        self.insert("reader", draft(key, text))
    }

    fn insert(&self, cwd: &str, record: Draft) -> String {
        memory::change(&self.cfg, &self.kb, cwd, Action::Add(record))
            .unwrap()
            .id
    }

    fn health(&self, scope: &str) -> Value {
        let snapshot = || {
            ["memory.json", "engram.db"]
                .map(|file| fs::read(self.kb.join("_system").join(file)).ok())
        };
        let before = snapshot();
        let output = Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.dir.path())
            .env("HOME", self.dir.path())
            .args([
                "--config",
                "config.json",
                "memory",
                "health",
                "--cwd",
                scope,
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(snapshot(), before);
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

fn draft(key: &str, text: &str) -> Draft {
    Draft {
        key: key.into(),
        text: text.into(),
        kind: Kind::Rule,
        source: None,
        check: None,
        expires: None,
        decay_type: DecayType::Unknown,
    }
}

fn issue<'a>(report: &'a Value, kind: &str) -> &'a Value {
    let hits: Vec<_> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["issue"] == kind)
        .collect();
    assert_eq!(hits.len(), 1, "{kind} {report}");
    assert!(hits[0]["advice"].as_str().is_some_and(|s| !s.is_empty()));
    hits[0]
}

#[test]
fn same_key_conflicts_expiry_and_unavailable_checks_preserve_their_distinct_states() {
    let a = Archive::new();
    assert_eq!(
        a.health("reader"),
        json!({"reviewed":0,"active":0,"findings":[]})
    );
    let first = a.add("cache", "AtlasCache 默认关闭。");
    a.add("CACHE", "AtlasCache 默认开启。");
    let old = a.add("retired", "仅限旧版。");
    let pending = a.insert(
        "reader",
        Draft {
            check: Some(Check::File("guide.md".into())),
            ..draft("docs", "核对本地指南。")
        },
    );
    let dead = a.add("other", "AtlasCache 默认关闭。");
    memory::change(&a.cfg, &a.kb, "reader", Action::Revoke(dead.clone())).unwrap();
    let file = a.kb.join("_system/memory.json");
    let mut data: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    data["entries"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|r| r["id"] == old)
        .unwrap()["expires"] = json!("2001-01-01");
    fs::write(file, serde_json::to_vec(&data).unwrap()).unwrap();
    let report = a.health("reader");
    assert_eq!(report["reviewed"], 5);
    assert_eq!(report["active"], 0);
    assert_eq!(report["findings"].as_array().unwrap().len(), 3);
    assert_eq!(
        issue(&report, "conflict")["records"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(issue(&report, "conflict").to_string().contains(&first));
    assert_eq!(issue(&report, "expired")["records"][0]["id"], old);
    assert_eq!(issue(&report, "pending")["records"][0]["id"], pending);
    assert!(!report.to_string().contains(&dead));
}

#[test]
fn duplicate_near_match_and_opposite_are_project_scoped_review_cues() {
    let a = Archive::new();
    let hit = run_search(
        &a.cfg,
        &a.kb,
        &SearchOptions {
            query: "AtlasCache".into(),
            ..Default::default()
        },
    )
    .unwrap()
    .0
    .remove(0);
    let source = Source {
        session_id: hit.canonical_id,
        reference: hit.reference.unwrap(),
    };
    let with_source = a.insert(
        "reader",
        Draft {
            source: Some(source),
            ..draft("one", "AtlasCache 默认关闭。")
        },
    );
    a.add("two", "AtlasCache 默认关闭。");
    a.add("three", "AtlasCache 默认开启。");
    a.add("language", "请用中文回复。");
    a.add("response", "用中文回复");
    let outside = a.insert("other", draft("outside", "AtlasCache 默认关闭。"));
    let report = a.health("both");
    assert_eq!(report["active"], 6);
    assert_eq!(report["findings"].as_array().unwrap().len(), 3, "{report}");
    let duplicate = issue(&report, "duplicate");
    let records = duplicate["records"].as_array().unwrap();
    assert_eq!(records.len(), 2);
    let linked = records.iter().find(|r| r["id"] == with_source).unwrap();
    assert_eq!(linked["source"]["session_id"], "codex:health");
    assert!(linked["source"]["reference"]
        .as_str()
        .unwrap()
        .contains('~'));
    assert_eq!(
        issue(&report, "similar")["records"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        issue(&report, "possible_opposite")["records"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(!report.to_string().contains(&outside));
    assert!(!report.to_string().contains("AtlasCache"));
    assert_eq!(a.health("other")["reviewed"], 1);
    assert_eq!(a.health("reader")["reviewed"], 5);
}

#[test]
fn review_cues_do_not_change_active_status_or_convert_examples_into_conflicts() {
    let a = Archive::new();
    a.insert(
        "reader",
        Draft {
            kind: Kind::Preference,
            ..draft("language", "这次请用中文回复。")
        },
    );
    a.insert(
        "reader",
        Draft {
            decay_type: DecayType::Dependency,
            ..draft("library", "依赖 Reader 版本。")
        },
    );
    for (key, text) in [
        ("paths-a", "使用 src/File.rs"),
        ("paths-b", "使用 src/file.rs"),
        ("if-a", "如果失败，请启用日志。"),
        ("if-b", "如果失败，请禁用日志。"),
        ("neg-a", "不要开启日志。"),
        ("neg-b", "不要关闭日志。"),
        ("ver-a", "使用 v1.0"),
        ("ver-b", "使用 v1.1"),
        ("toggle", "默认启用预览。"),
        ("unrelated", "默认禁用推送。"),
    ] {
        a.add(key, text);
    }
    let report = a.health("reader");
    assert_eq!(report["reviewed"], 12);
    assert_eq!(report["active"], 12);
    assert_eq!(report["findings"].as_array().unwrap().len(), 2, "{report}");
    assert_eq!(
        issue(&report, "temporary")["records"][0]["kind"],
        "preference"
    );
    assert_eq!(issue(&report, "review")["records"][0]["status"], "active");
}

#[test]
fn verb_pairs_in_quotes_or_command_flags_do_not_count_as_opposing_choices() {
    let a = Archive::new();
    a.add("start", "Enable compact output.");
    a.add("stop", "Disable compact output.");
    a.add("usage1", "文档中描述 \"开启导出\"");
    a.add("usage2", "文档中描述 \"关闭导出\"");
    a.add("flag1", "ExampleFlag --enable-log");
    a.add("flag2", "ExampleFlag --disable-log");
    let report = a.health("reader");
    let choices = issue(&report, "possible_opposite");
    assert!(choices["records"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["key"] == "start" || r["key"] == "stop"));
}

#[test]
fn health_finds_mixed_switch_verbs_and_sentence_periods_without_changing_paths() {
    let a = Archive::new();
    for (key, body) in [
        ("on", "Enable cache."),
        ("off", "Disable cache"),
        ("on2", "启用自动刷新"),
        ("off2", "关闭自动刷新"),
        ("on3", "开启离线同步"),
        ("off3", "禁用离线同步"),
        ("on4", "ENABLE auto-refresh."),
        ("off4", "DISABLE auto-refresh"),
        ("on5", "Enable HTTP2."),
        ("off5", "Disable HTTP2"),
        ("path1", "Enable ./cache."),
        ("path2", "Disable ./cache"),
        ("v1", "开启模块 v1.2"),
        ("v2", "关闭模块 v1.3"),
        ("neg", "请不要启用自动刷新"),
        ("quoted", "示例 `关闭自动刷新`"),
    ] {
        a.add(key, body);
    }
    let r = a.health("reader");
    let mut pairs: Vec<_> = r["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["issue"] == "possible_opposite")
        .map(|i| {
            let mut keys: Vec<_> = i["records"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x["key"].as_str().unwrap())
                .collect();
            keys.sort();
            keys
        })
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        [
            ["off", "on"],
            ["off2", "on2"],
            ["off3", "on3"],
            ["off4", "on4"],
            ["off5", "on5"]
        ]
    );
}

#[test]
fn english_opposites_ignore_only_verb_case_and_sentence_periods() {
    let a = Archive::new();
    for (key, body) in [
        ("on", "Enable cache."),
        ("off", "DISABLE cache"),
        ("on2", "Enable cache 2."),
        ("off2", "Disable cache 2"),
        ("on3", "Always eNaBlE CachePool 42"),
        ("off3", "Always DiSaBlE CachePool 42."),
        ("permit", "AlLoW Port 80."),
        ("deny", "fOrBiD Port 80"),
        ("permit2", "Allow traffic"),
        ("deny2", "FORBID traffic."),
    ] {
        a.add(key, body);
    }
    let report = a.health("reader");
    let mut pairs: Vec<_> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            assert_eq!(f["issue"], "possible_opposite");
            let mut keys: Vec<_> = f["records"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["key"].as_str().unwrap())
                .collect();
            keys.sort();
            keys
        })
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        [
            ["deny", "permit"],
            ["deny2", "permit2"],
            ["off", "on"],
            ["off2", "on2"],
            ["off3", "on3"]
        ]
    );
}

#[test]
fn english_opposites_preserve_identifiers_and_exclude_non_rules() {
    let a = Archive::new();
    for (i, (first, second)) in [
        ("Enable cache 2.", "DISABLE cache 3"),
        ("Enable CacheName", "DISABLE cacheName"),
        ("Enable ./Cache/2.", "DISABLE ./Cache/2"),
        ("Enable version 1.2.", "DISABLE version 1.2"),
        ("Enable beta", "ENABLE beta"),
        ("Do not ENABLE logging", "Do not disable logging"),
        ("Example: enABLE logs", "Example: DISABLE logs"),
        ("`Enable logs`", "`DISABLE logs`"),
        (
            "Enable logs and allow uploads",
            "DISABLE logs and allow uploads",
        ),
        ("Use /work/EnAbLe/cache", "Use /work/DISABLE/cache"),
        ("Use Example.ENABLE()", "Use Example.disable()"),
    ]
    .into_iter()
    .enumerate()
    {
        a.add(&format!("a{i}"), first);
        a.add(&format!("b{i}"), second);
    }
    let report = a.health("reader");
    assert_eq!(report["findings"], json!([]), "{report}");
}
