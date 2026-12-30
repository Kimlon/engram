//! Fixed, synthetic task replay. The supplied reformulations are an assisted
//! comparison, never a claim that the CLI can generate those words on its own.
//! Run with `cargo test --locked --test recall_replay -- --nocapture`.
//! ENGRAM_REPLAY_BASELINE=/path/to/old/engram adds the same 100 original queries.
//! The supplied query-only reformulations are frozen separately from the
//! curated ones. ENGRAM_REPLAY_REWRITES=/path/to/extra.json adds a third
//! comparison. All assisted runs reuse the 30 decision checks. "later" is
//! already included in the hit count.
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

const FIXTURE: &str = include_str!("fixtures/recall_replay.tsv");
type Rewrites = BTreeMap<String, Vec<String>>;

struct Case {
    id: &'static str,
    query: &'static str,
    first: &'static str,
    second: &'static str,
    rewrites: &'static str,
}

impl Case {
    fn group(&self) -> &'static str {
        self.id.trim_end_matches(|c: char| c.is_ascii_digit())
    }

    fn history(&self) -> bool {
        matches!(self.group(), "history" | "update")
    }
}

fn cases() -> Vec<Case> {
    let mut ids = HashSet::new();
    let mut queries = HashSet::new();
    let mut groups = BTreeMap::new();
    let mut cases = Vec::new();
    for line in FIXTURE.lines().filter(|line| !line.starts_with('#')) {
        let row: Vec<_> = line.split('\t').collect();
        assert!((4..=5).contains(&row.len()) && row.iter().all(|t| !t.is_empty()));
        let case = Case {
            id: row[0],
            query: row[1],
            first: row[2],
            second: row[3],
            rewrites: row.get(4).copied().unwrap_or_default(),
        };
        assert!(ids.insert(case.id) && queries.insert(case.query));
        *groups.entry(case.group()).or_insert(0) += 1;
        cases.push(case);
    }
    assert_eq!(
        groups,
        BTreeMap::from([
            ("exact", 15),
            ("paraphrase", 15),
            ("symptom", 20),
            ("history", 15),
            ("update", 15),
            ("distractor", 10),
            ("absent", 10),
        ])
    );
    cases
}

fn archive(cases: &[Case]) -> TempDir {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    let cfg = json!({"kb_root":dir.path().join("kb"),"sources_only":true,
        "sources":[{"agent":"codex","root":src}],
        "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
    fs::write(dir.path().join("config.json"), cfg.to_string()).unwrap();

    // Every distractor is newer than the desired result. For the negative
    // controls the real answer exists, but only in a sibling project.
    for (i, case) in cases.iter().enumerate() {
        for (j, text) in [case.first, case.second].into_iter().enumerate() {
            let outside = case.group() == "absent" && j == 0;
            let id = if outside {
                format!("outside-{}", case.id)
            } else {
                format!("{}-{j}", case.id)
            };
            let cwd = dir.path().join(if outside { "app-demo" } else { "app" });
            let ts = 1_796_083_200 + (2 * i + j) * 60;
            let (user, answer) = if case.group() == "update" && j == 1 {
                (text, "收到。")
            } else {
                ("请帮我核对一下。", text)
            };
            let header = json!({"type":"session_meta", "timestamp":ts,
                "payload":{"session_id":id,"cwd":cwd}});
            let prompt = json!({"type":"response_item","timestamp":ts+1,
                "payload":{"type":"message","role":"user","content":user}});
            let reply = json!({"type":"response_item","timestamp":ts+2,
                "payload":{"type":"message","role":"assistant","phase":"final_answer","content":answer}});
            fs::write(
                src.join(format!("rollout-{id}.jsonl")),
                format!("{header}\n{prompt}\n{reply}\n"),
            )
            .unwrap();
        }
    }
    dir
}

fn cli(dir: &TempDir, bin: &Path, args: &[&str]) -> Value {
    let out = Command::new(bin)
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("USERPROFILE", dir.path())
        .args(["--config", "config.json"])
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?} {out:?}");
    let body = String::from_utf8(out.stdout).unwrap();
    assert!(!body.contains("codex:outside-"), "out of scope: {args:?}");
    serde_json::from_str(&body).unwrap()
}

// Both specific excerpts must occur in chronological order and carry their
// respective source references. For reversals, the new instruction must be
// recognised as a user correction, not simply mentioned in a transcript.
fn status(dir: &TempDir, bin: &Path, case: &Case, cwd: &str, check_brief: bool) -> bool {
    let report = cli(
        dir,
        bin,
        &["decisions", case.query, "--cwd", cwd, "--status"],
    );
    let events = report["events"].as_array().unwrap();
    let position = |j: usize, expected: &str, role: &str| {
        // The decision parser may split one message on its comma. Require
        // the entire original joined sentence, preserving source and order.
        let id = format!("codex:{}-{j}", case.id);
        let mut parts = Vec::new();
        let mut last = None;
        for (i, event) in events.iter().enumerate() {
            if event["session_id"] == id
                && event["origin"]["role"] == role
                && event["origin"]["index"] == 0
                && event["reference"].as_str().is_some_and(|r| r.contains('~'))
            {
                parts.push(event["text"].as_str().unwrap());
                last = Some(i);
            }
        }
        last.filter(|_| parts.join("，") == expected)
    };
    let update = case.group() == "update";
    let Some(old) = position(0, case.first, "assistant") else {
        return false;
    };
    let Some(new) = position(1, case.second, if update { "prompt" } else { "assistant" }) else {
        return false;
    };
    // The compact view can reorder *different* subjects by urgency. It must
    // preserve both citations and distinguish a correction from the old rule.
    if check_brief {
        let brief = cli(
            dir,
            bin,
            &["recall", case.query, "--cwd", cwd, "--intent", "reflect"],
        );
        let text = brief["text"].as_str().unwrap();
        for event in [&events[old], &events[new]] {
            let id = event["session_id"].as_str().unwrap();
            let at = event["reference"].as_str().unwrap();
            let quote = event["text"].as_str().unwrap();
            assert!(
                text.contains(&format!("{id}\n- ")) && text.contains(&format!("[{at}] {quote}")),
                "{} missing {id} {at}: {text}",
                case.id
            );
        }
        if update {
            assert!(
                text.contains("更正前")
                    && text.contains("用户已更正")
                    && text.find("更正前") < text.rfind("用户修正"),
                "{}: {text}",
                case.id
            );
        }
    }
    if !update || old >= new {
        return old < new;
    }
    events[new]["kind"] == "user_update"
        && report["items"].as_array().unwrap().iter().any(|item| {
            let indices = item["evidence"].as_array().unwrap();
            item["status"] == "changed"
                && indices.contains(&json!(old))
                && indices.contains(&json!(new))
        })
}

#[derive(Default)]
struct Score {
    total: usize,
    passed: usize,
    later: usize,
    weak: usize,
    misses: Vec<&'static str>,
    wrong: Vec<&'static str>,
}

fn score_search(text: &str, case: &Case, score: &mut Score) {
    score.weak += usize::from(text.contains("证据不足"));
    // Pair the actual quote with its citation. A weak hit is still a false
    // positive on a no-answer question.
    let lines = text.lines().collect::<Vec<_>>();
    let target = format!("codex:{}-0 ", case.id);
    let rank = lines
        .windows(2)
        .filter(|w| w[0].contains("codex:") && w[0].contains('~'))
        .position(|w| w[0].contains(&target) && w[1].contains(case.first));
    let empty = text.contains("当前项目未命中") && !text.contains("codex:");
    if case.group() == "absent" {
        assert!(!text.contains(case.first), "outside evidence: {}", case.id);
        if empty {
            score.passed += 1;
        } else {
            score.wrong.push(case.id);
        }
    } else if let Some(rank) = rank {
        score.passed += 1;
        score.later += usize::from(rank > 0);
    } else if empty {
        score.misses.push(case.id);
    } else {
        score.wrong.push(case.id);
    }
}

fn replay(
    dir: &TempDir,
    bin: &Path,
    cases: &[Case],
    label: &str,
    rewrites: Option<&Rewrites>,
) -> BTreeMap<&'static str, Score> {
    let cwd = dir.path().join("app");
    let cwd = cwd.to_str().unwrap();
    let mut scores = BTreeMap::new();
    let mut returned_tokens = 0;
    let mut searches = 0;
    for case in cases {
        let score = scores.entry(case.group()).or_insert_with(Score::default);
        score.total += 1;
        if case.history() {
            if status(dir, bin, case, cwd, label == "current") {
                score.passed += 1;
            } else {
                score.misses.push(case.id);
            }
        } else {
            let mut args = vec!["recall", "--intent", "search", case.query, "--cwd", cwd];
            if let Some(map) = rewrites {
                for term in &map[case.id] {
                    args.extend(["--rewrite", term]);
                }
            }
            let report = cli(dir, bin, &args);
            assert_eq!(report["intent"], "search");
            let text = report["text"].as_str().unwrap();
            score_search(text, case, score);
            // Apply the same estimator to old and new CLI text, including
            // warnings and misses. Omit decision reports and query inputs.
            returned_tokens += engram::extract::est_tokens(text);
            searches += 1;
        }
    }
    assert_eq!(searches, 70);
    eprintln!("{label} searches={searches} returned_tokens={returned_tokens}");
    for (group, s) in &scores {
        assert_eq!(s.total, s.passed + s.wrong.len() + s.misses.len());
        eprintln!(
            "{label} {group} {}/{} later={} weak={} missing={:?} wrong={:?}",
            s.passed, s.total, s.later, s.weak, s.misses, s.wrong
        );
    }
    // Preserve first-position controls and explicit no-answer responses
    // from the frozen 2.8.0 baseline, including the identities of each miss.
    assert_eq!(scores["exact"].passed - scores["exact"].later, 15);
    let distractor = &scores["distractor"];
    assert!(distractor.passed - distractor.later >= 9);
    assert!(distractor
        .wrong
        .iter()
        .chain(&distractor.misses)
        .all(|&id| id == "distractor02"));
    assert!(scores["absent"]
        .wrong
        .iter()
        .all(|&id| matches!(id, "absent08" | "absent09" | "absent10")));
    if rewrites.is_none() {
        assert_eq!(scores["history"].passed, 15);
        assert_eq!(scores["update"].passed, 15);
    }
    scores
}

#[test]
fn original_and_reformulated_questions() {
    let cases = cases();
    let dir = archive(&cases);
    let current = Path::new(env!("CARGO_BIN_EXE_engram"));
    if let Some(before) = std::env::var_os("ENGRAM_REPLAY_BASELINE") {
        let baseline = Path::new(&before).canonicalize().unwrap();
        let build = cli(&dir, &baseline, &["build"]);
        assert_eq!(build["sessions_total"], 200);
        replay(&dir, &baseline, &cases, "baseline", None);
    }
    let build = cli(&dir, current, &["build"]);
    assert_eq!(build["sessions_total"], 200);
    assert_eq!(build["files_failed"], 0);
    let direct = replay(&dir, current, &cases, "current", None);
    assert_eq!(direct["distractor"].passed, 10);
    assert!(direct["absent"].weak >= direct["absent"].wrong.len());
    let search = cases
        .into_iter()
        .filter(|c| !c.history())
        .collect::<Vec<_>>();
    let curated = search
        .iter()
        .map(|c| {
            let terms = c.rewrites.split_terminator('|').map(String::from).collect();
            (c.id.to_owned(), terms)
        })
        .collect();
    let assisted = replay(&dir, current, &search, "curated", Some(&curated));
    let blind: Rewrites = serde_json::from_str(include_str!("fixtures/recall_blind.json")).unwrap();
    assert_eq!(blind.len(), search.len());
    let blinded = replay(&dir, current, &search, "blind", Some(&blind));
    if let Some(path) = std::env::var_os("ENGRAM_REPLAY_REWRITES") {
        let rewrites: Rewrites = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(rewrites.len(), search.len());
        replay(&dir, current, &search, "extra", Some(&rewrites));
    }
    for (group, curated_min, blind_min) in [("paraphrase", 13, 9), ("symptom", 20, 4)] {
        assert!(
            assisted[group].passed - assisted[group].later >= curated_min.max(direct[group].passed),
            "first-result regression for {group}"
        );
        assert!(
            blinded[group].passed >= blind_min,
            "query-only regression for {group}"
        );
    }
}
