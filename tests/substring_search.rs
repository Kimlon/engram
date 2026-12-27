//! Exercise literal fragments through the public search path, including the FTS tiers.
use engram::bindings::{self, Change};
use engram::config::Config;
use engram::db::Database;
use engram::model::{Artifact, CleanSession, Conclusion, SearchHit};
use engram::recall::{run_search, SearchOptions};
use engram::tokenizer::Tokenizer;
use tempfile::TempDir;

fn session(id: &str, title: &str) -> CleanSession {
    CleanSession {
        canonical_id: format!("codex:{id}"),
        id: id.into(),
        agent: "codex".into(),
        title: title.into(),
        title_src: "client".into(),
        cwd: "/work/atlas".into(),
        start: 1_765_000_000.0,
        end: 1_765_000_001.0,
        msgs: 1,
        prompts: vec![],
        asst: vec![],
        source_path: "winner.sqlite".into(),
        raw_chars: title.len(),
        tokens: 0,
        conclusions: vec![],
        artifacts: vec![],
        tags: vec![],
        entities: vec![],
        content_hash: id.into(),
    }
}

#[test]
fn bulk_fts_uses_real_rowids_even_after_replacement_or_trigger_redirects() -> anyhow::Result<()> {
    let tokenizer = Tokenizer::new(&[], &[]);
    for redirect in ["", "TEMP", "MAIN"] {
        let root = TempDir::new()?;
        let mut db = Database::open(root.path())?;
        // Empty FTS and sessions tables do not imply that the next rowid is 1.
        db.conn
            .execute_batch("INSERT INTO sqlite_sequence(name,seq) VALUES('sessions',888);")?;
        if !redirect.is_empty() {
            let prefix = if redirect == "TEMP" { "TEMP" } else { "" };
            db.conn.execute_batch(&format!(
                "CREATE {prefix} TRIGGER redirect AFTER INSERT ON sessions BEGIN
                     UPDATE sessions SET doc_id=NEW.doc_id+2 WHERE doc_id=NEW.doc_id;
                 END;"
            ))?;
        }
        let mut rows: Vec<_> = (0..67)
            .map(|i| {
                let mut s = session(&format!("k{i:03}"), &format!("lookup{i}"));
                if i == 32 {
                    s.asst = vec![format!(
                        "{} MiddleNeedle {}",
                        " ".repeat(12_050),
                        " ".repeat(12_050)
                    )];
                    s.raw_chars += s.asst[0].len();
                }
                (s, String::new(), vec![])
            })
            .collect();
        for turn in 0..2 {
            if turn == 1 {
                // An old archive can have sessions but no remaining FTS rows.
                db.conn
                    .execute_batch("DELETE FROM session_chunks; DELETE FROM sessions_fts;")?;
                for (s, _, _) in &mut rows {
                    s.title.push_str(" repair");
                }
            }
            db.commit_incremental_atomically(&[], &[], &[], &rows, &tokenizer)?;
            let mut postings = db.conn.prepare(
                "SELECT s.doc_id,s.canonical_id,f.title_tok FROM sessions s
                 JOIN sessions_fts f ON f.rowid=s.doc_id ORDER BY s.canonical_id",
            )?;
            let mut actual = postings.query([])?;
            for (s, _, _) in &rows {
                let row = actual.next()?.expect("missing full text row");
                assert!(row.get::<_, i64>(0)? > 888);
                assert_eq!(row.get::<_, String>(1)?, s.canonical_id);
                assert_eq!(
                    row.get::<_, String>(2)?,
                    tokenizer.tokenize_for_fts(&s.title)
                );
            }
            assert!(actual.next()?.is_none());
            let owner: String = db.conn.query_row(
                "SELECT s.canonical_id FROM sessions_fts f
                 JOIN session_chunks c ON f.rowid=-c.chunk_id JOIN sessions s USING(doc_id)
                 WHERE sessions_fts MATCH 'middleneedle'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(owner, rows[32].0.canonical_id);
        }
    }
    Ok(())
}

// Keep the indexed window and the complete transcript independently controllable.
fn archive(sessions: impl IntoIterator<Item = CleanSession>) -> TempDir {
    let root = TempDir::new().unwrap();
    let mut db = Database::open(root.path()).unwrap();
    let rows = sessions
        .into_iter()
        .map(|s| (s, String::new(), vec![]))
        .collect::<Vec<_>>();
    db.upsert_sessions(&rows, &Tokenizer::new(&[], &[]))
        .unwrap();
    root
}

fn transcript(root: &TempDir, id: &str, path: &str, prompt: &str, reply: &str) {
    let db = Database::open(root.path()).unwrap();
    let n = db.conn.execute(
        "INSERT INTO source_records (source_path, canonical_id, native_id, agent, source_priority,
             msgs, raw_chars, title, title_src, cwd, start_ts, end_ts, prompts_json, asst_json)
         SELECT ?2, canonical_id, id, agent, 10, 2, raw_chars, title, title_src, cwd,
             start_ts, end_ts, json_array(?3), json_array(?4) FROM sessions WHERE id = ?1",
        [id, path, prompt, reply],
    ).unwrap();
    assert_eq!(n, 1);
}

fn fragments(root: &TempDir, query: &str) -> Vec<SearchHit> {
    let opts = SearchOptions {
        query: query.into(),
        limit: 20,
        ..SearchOptions::default()
    };
    let hits = run_search(&Config::default(), root.path(), &opts)
        .unwrap()
        .0;
    assert!(
        hits.iter().all(|h| h.tier == 1),
        "{query} unexpectedly hit FTS: {hits:?}"
    );
    hits
}

#[test]
fn metadata_and_winning_transcript_match_once_per_session() {
    let marker = "XXFENNECZZ";
    let mut prompt = session("prompt", "Sample");
    prompt.prompts.push(marker.into());
    let mut tail = session("tail", "Sample");
    tail.asst.push(marker.into());
    let mut conclusion = session("conclusion", "Sample");
    conclusion.conclusions.push(Conclusion {
        kind: "decision".into(),
        text: marker.into(),
        origin: None,
    });
    let mut artifact = session("artifact", "Sample");
    artifact.artifacts.push(Artifact {
        kind: "path".into(),
        value: marker.into(),
    });
    let root = archive([
        session("title", marker),
        prompt,
        tail,
        conclusion,
        artifact,
        session("body", "Sample"),
        session("earlier", "Sample"),
        session("unrelated", "Sample"),
    ]);
    transcript(
        &root,
        "body",
        "winner.sqlite",
        "Question",
        &format!("{} {marker}", "记录".repeat(9000)),
    );
    transcript(&root, "earlier", "winner.sqlite", marker, "Answer");
    transcript(&root, "unrelated", "winner.sqlite", "Question", "Answer");
    transcript(
        &root,
        "unrelated",
        "discarded.sqlite",
        marker,
        "xxdiscardedonlyzz",
    );

    let hits = fragments(&root, "fennec");
    let mut ids = hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>();
    ids.sort_unstable();
    assert_eq!(
        ids,
        [
            "artifact",
            "body",
            "conclusion",
            "earlier",
            "prompt",
            "tail",
            "title"
        ]
    );
    let body = hits.iter().find(|h| h.id == "body").unwrap();
    assert_eq!(body.match_field, "assistant");
    assert!(body.snippet.contains(marker));
    assert!(fragments(&root, "discardedonly").is_empty());
}

#[test]
fn literal_terms_keep_sqlite_ascii_folding_and_the_six_piece_limit() {
    let root = archive([
        session("sixth", "XXFENNECZZ"),
        session("seventh", "XXNARWHALZZ"),
        session("lower", "xxéZZYY"),
        session("upper", "xxÉZZYY"),
    ]);
    let hits = fragments(
        &root,
        "qxone，qxtwo、qxthree; qxfour；qxfive,,FeNNeC narwhal",
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "sixth");
    // The query has already been lowercased. SQLite lower() leaves stored É intact.
    let hits = fragments(&root, "ézz");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "lower");
    assert_eq!(fragments(&root, "fennec，narwhal fennec").len(), 2);
    for query in [
        "qznohits",
        ",，、;；",
        "qxone qxtwo qxthree qxfour qxfive qxsix fennec",
    ] {
        assert!(fragments(&root, query).is_empty(), "{query}");
    }
}

#[test]
fn fallback_respects_bound_projects_time_agent_tag_and_pagination() {
    let mut rows = Vec::new();
    for id in [
        "first", "second", "bound", "moved", "sibling", "old", "wrongtag", "other",
    ] {
        let mut row = session(id, "XXFENNECZZ");
        row.tags.push("Atlas".into());
        match id {
            "bound" => row.cwd.clear(),
            "sibling" => row.cwd = "/work/atlas-copy".into(),
            "old" => {
                row.start = 1_500_000_000.0;
                row.end = row.start + 1.0;
            }
            "wrongtag" => row.tags = vec!["AtlasExtra".into()],
            "other" => {
                row.agent = "claude".into();
                row.canonical_id = "claude:other".into();
            }
            "second" => row.entities.append(&mut row.tags),
            _ => {}
        }
        rows.push(row);
    }
    let root = archive(rows);
    let cfg = Config::default();
    for (id, directory) in [
        ("codex:bound", "/work/atlas"),
        ("codex:moved", "/work/other"),
    ] {
        bindings::change(&cfg, root.path(), id, Change::Bind(directory.into())).unwrap();
    }
    let page = |offset, limit| {
        let opts = SearchOptions {
            query: "fennec".into(),
            since: Some("2024-01-01".into()),
            agent: Some("Codex".into()),
            cwd: Some("/work/atlas".into()),
            tag: Some("atlas".into()),
            offset,
            limit,
            ..SearchOptions::default()
        };
        run_search(&cfg, root.path(), &opts)
            .unwrap()
            .0
            .into_iter()
            .map(|h| h.id)
            .collect::<Vec<_>>()
    };
    let all = page(0, 10);
    assert_eq!(all, ["bound", "first", "second"]);
    assert_eq!([page(0, 2), page(2, 2)].concat(), all);
    assert!(page(3, 1).is_empty());
}

#[test]
fn mixed_quote_survives_split_identifiers_full_fts_pages_and_filters() {
    let mut exact = session("quoted", "Brief");
    exact.prompts.push("coding是我company的标记".into());
    let mut outside = exact.clone();
    outside.id = "outside".into();
    outside.canonical_id = "codex:outside".into();
    outside.cwd = "/another/repo".into();
    let root = archive([
        exact,
        outside,
        session("first", "ng co"),
        session("second", "co"),
        session("third", "ng"),
    ]);
    let page = |offset, limit| {
        let opts = SearchOptions {
            query: "ng是我co".into(),
            cwd: Some("/work/atlas".into()),
            offset,
            limit,
            ..Default::default()
        };
        run_search(&Config::default(), root.path(), &opts)
            .unwrap()
            .0
    };
    let all = page(0, 10);
    assert_eq!(all.len(), 4);
    assert_eq!(all[0].id, "quoted");
    assert_eq!(all[0].tier, 1);
    assert!(all[0].snippet.contains("ng是我co"));
    let ids = |hits: Vec<SearchHit>| hits.into_iter().map(|h| h.id).collect::<Vec<_>>();
    assert_eq!(ids(all), [ids(page(0, 1)), ids(page(1, 3))].concat());
}

#[test]
fn fts_hits_precede_summary_fragments_and_suppress_deep_body_scans() {
    let root = archive([
        session("exact", "fennec"),
        session("alias", "vulpes"),
        session("fragment", "xxfenneczz"),
        session("body", "Sample"),
    ]);
    transcript(&root, "body", "winner.sqlite", "Question", "xxfenneczz");
    let cfg = Config {
        synonyms: vec![vec!["fennec".into(), "vulpes".into()]],
        ..Config::default()
    };
    let page = |offset, limit| {
        let opts = SearchOptions {
            query: "fennec".into(),
            offset,
            limit,
            ..SearchOptions::default()
        };
        run_search(&cfg, root.path(), &opts)
            .unwrap()
            .0
            .into_iter()
            .map(|h| (h.id, h.tier))
            .collect::<Vec<_>>()
    };
    let all = page(0, 10);
    assert_eq!(
        all,
        [
            ("exact".into(), 3),
            ("alias".into(), 2),
            ("fragment".into(), 1)
        ]
    );
    assert_eq!([page(0, 2), page(2, 2)].concat(), all);
}
