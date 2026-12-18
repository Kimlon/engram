use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::recall::{run_search, workspace_matches, SearchOptions};
use serde_json::json;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn session(dir: &TempDir, id: &str, cwd: &str, prompt: &str, reply: &str) {
    let meta =
        json!({"type":"session_meta","timestamp":1765000000,"payload":{"session_id":id,"cwd":cwd}});
    let message = |role, text| {
        json!({"type":"response_item","timestamp":1765000001,
            "payload":{"type":"message","role":role,"content":text}})
    };
    fs::write(
        dir.path().join(format!("rollout-{id}.jsonl")),
        format!(
            "{meta}\n{}\n{}\n",
            message("user", prompt),
            message("assistant", reply)
        ),
    )
    .unwrap();
}

fn build(src: &TempDir) -> Config {
    let cfg = Config {
        kb_root: src.path().join("kb").to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src.path().to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };
    run_build(&cfg, Path::new(&cfg.kb_root), &BuildOptions::default()).unwrap();
    cfg
}

fn ids(
    cfg: &Config,
    query: &str,
    cwd: &str,
    synonyms: bool,
    offset: usize,
    limit: usize,
) -> Vec<String> {
    let (hits, _, _) = run_search(
        cfg,
        Path::new(&cfg.kb_root),
        &SearchOptions {
            query: query.into(),
            cwd: Some(cwd.into()),
            use_synonyms: synonyms,
            offset,
            limit,
            ..Default::default()
        },
    )
    .unwrap();
    hits.into_iter().map(|h| h.id).collect()
}

#[test]
fn alias_is_query_only_and_matches_directory_boundaries() {
    let dir = TempDir::new().unwrap();
    let paths = [
        ("a", "/work/atlas"),
        ("b", "/clones/atlas"),
        ("c", "/work/atlas/sub"),
        ("d", "/training/atlas"),
        ("e", "/nested/work/atlas"),
        ("f", "/work/atlasqa"),
        ("g", "/WORK/atlas"),
    ];
    for (id, cwd) in paths {
        session(&dir, id, cwd, "AtlasArchiveRouter Q", "Ready");
    }
    let mut cfg = build(&dir);
    let signature = cfg.pipeline_fingerprint();
    assert_eq!(
        ids(&cfg, "", "atlas", true, 0, 20),
        ["a", "b", "c", "d", "e", "g"]
    );
    cfg.workspace_aliases.insert(
        "atlas".into(),
        vec!["/work/atlas/".into(), "/clones/atlas".into()],
    );
    cfg.validate().unwrap();
    assert_eq!(cfg.pipeline_fingerprint(), signature);
    for query in ["", "AtlasArchiveRouter", "hiveRoute"] {
        let mut matches = ids(&cfg, query, "AtLaS", true, 0, 20);
        matches.sort();
        assert_eq!(matches, ["a", "b", "c"]);
        let mut matches = ids(&cfg, query, "/work/atlas", true, 0, 20);
        matches.sort();
        assert_eq!(matches, ["a", "c"]);
    }
    for (key, cwd) in paths {
        assert_eq!(
            workspace_matches(&cfg, "atlas", cwd),
            matches!(key, "a" | "b" | "c")
        );
    }
    assert!(!workspace_matches(&cfg, "atlas", "/work/atlas/../other"));
    assert!(!workspace_matches(&cfg, "atlas", ""));
    assert!(!workspace_matches(&cfg, "ATLAS/", "/training/atlas"));
    assert!(workspace_matches(&cfg, "atlas/", "/clones/atlas/sub"));
    let here = std::env::current_dir().unwrap();
    assert!(workspace_matches(&cfg, ".", &here.to_string_lossy()));
    assert!(!workspace_matches(&cfg, ".", "/elsewhere"));
    assert!(workspace_matches(
        &cfg,
        r"C:\Users\Team",
        "c:/users/team/docs"
    ));
    assert!(workspace_matches(
        &cfg,
        r"\\Host\Shared\app",
        "//host/shared/APP/sub"
    ));
    assert!(!workspace_matches(&cfg, r"C:\Users\Team", "c:/users/team2"));
}

#[test]
fn invalid_workspace_settings_are_rejected() {
    let mut legacy: Config = serde_json::from_str("{}").unwrap();
    legacy.validate().unwrap();
    assert!(legacy.workspace_aliases.is_empty());
    for aliases in [
        json!({"": ["/work"]}),
        json!({"x": []}),
        json!({"x": [""]}),
        json!({"x": ["/work", "relative"]}),
        json!({"x":["/one"],"X":["/two"]}),
        json!({".":["/one"]}),
        json!({"/repo":["/two"]}),
        json!({"C:":["/two"]}),
    ] {
        let mut cfg: Config =
            serde_json::from_value(json!({"workspace_aliases": aliases})).unwrap();
        assert!(cfg.validate().is_err(), "{aliases}");
    }
}

#[test]
fn bilingual_concepts_beat_partial_literal_matches_and_preserve_pagination() {
    let dir = TempDir::new().unwrap();
    let cases = [
        ("登录态", "崩溃", "auth crash"),
        ("检索", "延迟", "search latency"),
        ("缓存", "并发", "cache concurrency"),
        ("数据库", "性能", "database performance"),
    ];
    for (i, (cn, _, en)) in cases.iter().enumerate() {
        let cwd = format!("/example/case-{i}");
        for j in 0..6 {
            session(
                &dir,
                &format!("p{i}-{j}"),
                &cwd,
                &format!("{cn} 的图片"),
                cn,
            );
        }
        session(&dir, &format!("target{i}"), &cwd, "Explain the issue", en);
    }
    let cfg = build(&dir);
    for (i, (cn, other, en)) in cases.iter().enumerate() {
        let cwd = format!("/example/case-{i}");
        let target = format!("target{i}");
        let query = format!("{cn} {other}");
        let all = ids(&cfg, &query, &cwd, true, 0, 20);
        assert_eq!(all.len(), 7);
        assert_eq!(all[0], target, "{query}: {all:?}");
        let mut pages = ids(&cfg, &query, &cwd, true, 0, 4);
        pages.extend(ids(&cfg, &query, &cwd, true, 4, 4));
        assert_eq!(pages, all);
        assert!(!ids(&cfg, &query, &cwd, false, 0, 20).contains(&target));
        for text in [en.to_string(), format!("为什么{cn}{other}？")] {
            assert_eq!(
                ids(&cfg, &text, &cwd, true, 0, 1),
                [target.as_str()],
                "{text}"
            );
        }
    }
}

#[test]
fn exact_symbols_and_error_codes_outrank_split_or_similar_tokens() {
    let dir = TempDir::new().unwrap();
    let cases = [
        ("UserAuthMiddleware", "user auth middleware"),
        ("SQLITE_BUSY", "sqlite busy"),
        ("0x80070005", "0x80070006"),
        ("atlas.router", "atlas router"),
        ("ERR-410", "err 410"),
    ];
    for (i, (code, other)) in cases.iter().enumerate() {
        let cwd = format!("/work/case-{i}");
        session(
            &dir,
            &format!("noise{i}"),
            &cwd,
            &format!("{other} 延迟"),
            &format!("{other} 延迟"),
        );
        session(
            &dir,
            &format!("exact{i}"),
            &cwd,
            "Detailed findings",
            &format!("Investigate latency in {code}."),
        );
    }
    let cfg = build(&dir);
    for (i, (code, _)) in cases.iter().enumerate() {
        let cwd = format!("/work/case-{i}");
        for q in [code.to_string(), format!("{code} 延迟"), format!("{code}.")] {
            assert_eq!(
                ids(&cfg, &q, &cwd, true, 0, 1),
                [format!("exact{i}")],
                "{q}"
            );
        }
    }
}

#[test]
fn coverage_unifies_disjoint_fts_chunks_without_counting_duplicates() {
    let dir = TempDir::new().unwrap();
    let padding = "长记录的测试内容。".repeat(1650);
    session(
        &dir,
        "exact",
        "/long",
        "search",
        &format!("{padding} latency {padding}"),
    );
    session(
        &dir,
        "noise",
        "/long",
        "检索",
        &format!("{padding} 检索 {padding} 检索"),
    );
    let cfg = build(&dir);
    assert_eq!(
        ids(&cfg, "检索 延迟", "/long", true, 0, 2),
        ["exact", "noise"]
    );
}

#[test]
fn repeated_translations_do_not_multiply_a_concepts_weight() {
    let dir = TempDir::new().unwrap();
    session(&dir, "noise", "/app", "检索 召回 反查", "检索 召回 反查");
    session(&dir, "both", "/app", "Investigate", "lookup latency");
    let mut cfg = build(&dir);
    cfg.synonyms = vec![vec!["检索".into(), "反查".into(), "lookup".into()]];
    for query in ["反查 延迟", "检索 召回 反查 延迟", "反查 检索 召回 延迟"] {
        assert_eq!(ids(&cfg, query, "/app", true, 0, 10), ["both", "noise"]);
        assert_eq!(ids(&cfg, query, "/app", false, 0, 10), ["noise"]);
    }
}

#[test]
fn a_focused_title_beats_accidental_coverage_without_dropping_the_next_page() {
    let dir = TempDir::new().unwrap();
    session(
        &dir,
        "focus",
        "/repo",
        "orchid sampler",
        "Measure the device.",
    );
    session(
        &dir,
        "diffuse",
        "/repo",
        "杂项讨论",
        "orchid.\nLater a sampler.\nAn unrelated timestamp.",
    );
    session(&dir, "other", "/repo", "timestamp", "per event");
    let cfg = build(&dir);
    let query = "orchid sampler timestamp";
    let all = ids(&cfg, query, "/repo", true, 0, 5);
    assert_eq!(all, ["focus", "diffuse", "other"]);
    let mut pages = ids(&cfg, query, "/repo", true, 0, 1);
    pages.extend(ids(&cfg, query, "/repo", true, 1, 2));
    assert_eq!(all, pages);
}

#[test]
fn question_fillers_do_not_create_false_positives_but_remain_searchable_alone() {
    let dir = TempDir::new().unwrap();
    session(&dir, "note", "/test", "那个方案已经确认。", "文件已归档。");
    let cfg = build(&dir);
    assert!(ids(&cfg, "那个 nonexistentquartz", "/test", true, 0, 5).is_empty());
    assert_eq!(ids(&cfg, "那个", "/test", true, 0, 5), ["note"]);
}

#[test]
fn packaging_queries_respect_the_synonym_switch() {
    let dir = TempDir::new().unwrap();
    session(
        &dir,
        "desktop",
        "/test",
        "Release files",
        "The installer is ready.",
    );
    let cfg = build(&dir);
    assert_eq!(ids(&cfg, "打包", "/test", true, 0, 5), ["desktop"]);
    assert!(ids(&cfg, "打包", "/test", false, 0, 5).is_empty());
}

#[test]
fn identifier_digits_cannot_retrieve_an_unrelated_port() {
    let dir = TempDir::new().unwrap();
    session(&dir, "port", "/work", "listening on 8080", "HTTP 503.");
    session(
        &dir,
        "symbol",
        "/work",
        "Compressing files",
        "NightlyBundle8080 is ready.",
    );
    let cfg = build(&dir);
    for q in ["NoSuchService8080", "absent_key_8080", "absent-key-8080"] {
        assert!(ids(&cfg, q, "/work", true, 0, 5).is_empty(), "{q}");
    }
    let exact = ids(&cfg, "NightlyBundle8080", "/work", true, 0, 5);
    assert_eq!(exact, ["symbol"]);
    for q in ["8080", "port 8080.", "NoSuchService8080 8080"] {
        assert!(
            ids(&cfg, q, "/work", true, 0, 5).contains(&"port".to_owned()),
            "{q}"
        );
    }
    assert_eq!(ids(&cfg, "HTTP 503", "/work", true, 0, 1), ["port"]);
}
