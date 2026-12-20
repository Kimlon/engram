use chrono::Local;
use engram::bindings::{self, Change};
use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use engram::inspect::Check;
use engram::memory::{
    self, Action, DecayType, Draft, EnforcementKind, Kind, Record, Source, Status,
};
use engram::recall::{run_search, SearchOptions};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

const TOPIC: &str = "PersistentFerry";
const SESSION: &str = "codex:memory-1";

struct Archive {
    _dir: TempDir,
    cfg: Config,
    kb: PathBuf,
    project: PathBuf,
}

impl Archive {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let kb = root.join("kb");
        let project = root.join("reader");
        fs::create_dir(&project).unwrap();
        fs::create_dir(root.join("codex")).unwrap();
        let cfg: Config = serde_json::from_value(json!({
            "kb_root":kb, "sources_only":true,
            "sources":[{"agent":"codex", "root":root.join("codex")}],
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0},
            "workspace_aliases":{"reading":[project],"other":[root.join("reader-old")],
                "both":[project,root.join("reader-old")]}
        }))
        .unwrap();
        let archive = Self {
            _dir: dir,
            cfg,
            kb,
            project,
        };
        archive.rebuild("保持手动开启");
        archive
    }

    fn rebuild(&self, rule: &str) {
        let meta = json!({"type":"session_meta","timestamp":1765000000,
            "payload":{"id":"memory-1","cwd":self.project}});
        let user = json!({"type":"event_msg","timestamp":1765000001,
            "payload":{"type":"user_message","message":format!("{TOPIC} {rule}")}});
        fs::write(
            self._dir.path().join("codex/rollout-memory-1.jsonl"),
            format!("{meta}\n{user}\n"),
        )
        .unwrap();
        let summary = run_build(
            &self.cfg,
            &self.kb,
            &BuildOptions {
                force: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(summary.sessions_total, 1, "{:?}", summary.warnings);
    }

    fn project(&self) -> &str {
        self.project.to_str().unwrap()
    }

    fn file(&self) -> PathBuf {
        self.kb.join("_system/memory.json")
    }

    fn edit(&self, action: Action) -> Record {
        memory::change(&self.cfg, &self.kb, "reading", action).unwrap()
    }

    fn reject(&self, cwd: &str, action: Action) {
        let before = fs::read(self.file()).ok();
        assert!(memory::change(&self.cfg, &self.kb, cwd, action).is_err());
        assert_eq!(fs::read(self.file()).ok(), before);
    }

    fn list(&self, cwd: &str) -> Vec<Record> {
        memory::list(&self.cfg, &self.kb, cwd).unwrap()
    }

    fn source(&self) -> Source {
        let (hits, _, _) = run_search(
            &self.cfg,
            &self.kb,
            &SearchOptions {
                query: TOPIC.into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(hits[0].canonical_id, SESSION);
        Source {
            session_id: SESSION.into(),
            reference: hits[0].reference.clone().unwrap(),
        }
    }
}

fn draft(text: &str) -> Draft {
    Draft {
        key: "matching".into(),
        kind: Kind::Preference,
        text: text.into(),
        source: None,
        expires: None,
        check: None,
        decay_type: Default::default(),
    }
}

#[test]
fn conflicts_are_local_and_resolution_retains_history_without_revival() {
    let a = Archive::new();
    let first = a.edit(Action::Add(draft("开关默认关闭")));
    assert_eq!(first.status, Status::Active);
    assert_eq!(a.list(a.project())[0].id, first.id);
    assert!(a.list("other").is_empty());
    a.reject("reading", Action::Add(draft("开关默认关闭")));
    a.reject("both", Action::Add(draft("不要猜写入哪个目录")));
    a.reject("other", Action::Forget(first.id.clone()));
    a.reject("reading", Action::Revoke(first.id[..10].into()));
    assert!(memory::list(&a.cfg, &a.kb, "reader").is_err());
    assert!(memory::list(&a.cfg, &a.kb, "").is_err());
    let other = memory::change(&a.cfg, &a.kb, "other", Action::Add(draft("另一个项目"))).unwrap();
    assert_eq!(other.status, Status::Active);
    assert_eq!(a.list("both").len(), 2);
    let second = a.edit(Action::Add(Draft {
        key: "Matching".into(),
        ..draft("开关默认开启")
    }));
    assert_eq!(second.status, Status::Conflict);
    let records = a.list("READING/");
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|r| r.status == Status::Conflict));
    let confirmed = a.edit(Action::Confirm(first.id.clone()));
    assert_eq!(confirmed.status, Status::Active);
    let records = a.list("reading");
    let replaced = records.iter().find(|r| r.id == second.id).unwrap();
    assert_eq!(replaced.status, Status::Superseded);
    assert_eq!(replaced.superseded_by.as_ref(), Some(&first.id));
    a.reject("reading", Action::Confirm(second.id));
    assert_eq!(
        a.edit(Action::Revoke(first.id.clone())).status,
        Status::Revoked
    );
    assert_eq!(
        a.edit(Action::Confirm(first.id.clone())).status,
        Status::Active
    );
    a.reject(
        "reading",
        Action::Replace(
            first.id.clone(),
            Draft {
                key: "unrelated".into(),
                ..draft("无关主题")
            },
        ),
    );
    let new = a.edit(Action::Replace(first.id.clone(), draft("仅限用户手动启用")));
    assert_eq!(new.status, Status::Active);
    let removed = a.edit(Action::Forget(new.id.clone()));
    assert_eq!(removed.status, Status::Forgotten);
    assert!(removed.text.is_empty() && removed.key.is_empty());
    let raw = fs::read_to_string(a.file()).unwrap();
    assert!(!raw.contains("仅限用户手动启用") && !raw.contains(&new.id));
    assert!(a
        .list("reading")
        .iter()
        .all(|r| r.status == Status::Superseded));
    assert_eq!(a.list("other")[0].status, Status::Active);
}

#[test]
fn expiration_and_file_checks_are_derived_at_read_time() {
    let a = Archive::new();
    let today = Local::now().date_naive();
    a.reject(
        "reading",
        Action::Add(Draft {
            expires: today.pred_opt(),
            ..draft("已过期")
        }),
    );
    a.reject(
        "reading",
        Action::Add(Draft {
            check: Some(Check::File("../outside".into())),
            ..draft("不能越界")
        }),
    );
    let item = a.edit(Action::Add(Draft {
        check: Some(Check::File("guide.md".into())),
        expires: Some(today),
        ..draft("参考项目手册")
    }));
    assert_eq!(item.status, Status::Pending);
    a.reject("reading", Action::Confirm(item.id.clone()));
    let before = fs::read(a.file()).unwrap();
    fs::write(a.project.join("guide.md"), "example").unwrap();
    assert_eq!(a.list("reading")[0].status, Status::Active);
    fs::remove_file(a.project.join("guide.md")).unwrap();
    assert_eq!(a.list("reading")[0].status, Status::Pending);
    assert_eq!(fs::read(a.file()).unwrap(), before);
    let mut data: Value = serde_json::from_slice(&before).unwrap();
    data["entries"][0]["expires"] = json!(today.pred_opt());
    fs::write(a.file(), data.to_string()).unwrap();
    assert_eq!(a.list("reading")[0].status, Status::Expired);
    a.reject("reading", Action::Confirm(item.id.clone()));
    let renewed = a.edit(Action::Replace(item.id, draft("新约定")));
    assert_eq!(renewed.status, Status::Active);
}

#[test]
fn source_must_match_current_binding_and_checked_message_then_be_purged_with_its_session() {
    let a = Archive::new();
    let source = a.source();
    let linked = |s| {
        Action::Add(Draft {
            source: Some(s),
            ..draft("引用规则")
        })
    };
    a.reject("other", linked(source.clone()));
    a.reject(
        "reading",
        linked(Source {
            session_id: "codex:memory".into(),
            ..source.clone()
        }),
    );
    a.reject(
        "reading",
        linked(Source {
            reference: source.reference.split_once('~').unwrap().0.into(),
            ..source.clone()
        }),
    );
    let item = a.edit(linked(source.clone()));
    assert_eq!(item.status, Status::Active);
    bindings::change(&a.cfg, &a.kb, SESSION, Change::Bind("other".into())).unwrap();
    assert_eq!(a.list("reading")[0].status, Status::Pending);
    assert!(a.list("other").is_empty());
    bindings::change(&a.cfg, &a.kb, SESSION, Change::Undo).unwrap();
    assert_eq!(a.list("reading")[0].status, Status::Active);
    a.rebuild("改变原文，校验码也会改变");
    assert_eq!(a.list("reading")[0].status, Status::Pending);
    a.reject("reading", Action::Confirm(item.id.clone()));
    a.reject(
        "reading",
        Action::Add(Draft {
            source: Some(source),
            ..draft("旧引用")
        }),
    );
    let replacement = a.edit(Action::Replace(item.id, draft("独立的后来决定")));
    let ids = [SESSION.to_owned()].into_iter().collect();
    assert_eq!(memory::purge_sources(&a.kb, &ids).unwrap(), 1);
    assert_eq!(memory::purge_sources(&a.kb, &ids).unwrap(), 0);
    assert!(!fs::read_to_string(a.file()).unwrap().contains("引用规则"));
    assert_eq!(a.list("reading")[0].id, replacement.id);
}

#[test]
fn sensitive_or_corrupt_data_is_not_written_back() {
    let a = Archive::new();
    let secret = "password=ExampleSecret42!";
    a.reject(
        "reading",
        Action::Add(Draft {
            key: secret.into(),
            ..draft("密钥")
        }),
    );
    a.reject(
        "reading",
        Action::Add(Draft {
            key: "password".into(),
            ..draft("ExampleSecret42!")
        }),
    );
    let item = a.edit(Action::Add(draft(secret)));
    assert!(!item.text.contains("ExampleSecret42"));
    let bytes = fs::read(a.file()).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("ExampleSecret42"));
    let original: Value = serde_json::from_slice(&bytes).unwrap();
    memory::validate(&bytes).unwrap();
    for field in ["source", "check", "expires", "status", "superseded_by"] {
        let mut data = original.clone();
        data["entries"][0].as_object_mut().unwrap().remove(field);
        assert!(
            memory::validate(data.to_string().as_bytes()).is_err(),
            "{field}"
        );
    }
    for (key, bad) in [
        ("status", json!("activee")),
        ("id", json!("m1-short")),
        ("status", json!("expired")),
        ("text", json!(secret)),
        ("superseded_by", json!(&item.id)),
    ] {
        let mut data = original.clone();
        data["entries"][0][key] = bad;
        assert!(
            memory::validate(data.to_string().as_bytes()).is_err(),
            "{key}"
        );
    }
    for corrupt in [
        json!({"version":2,"entries":[]}),
        json!({"version":1,"entries":[original["entries"][0],original["entries"][0]]}),
    ] {
        fs::write(a.file(), corrupt.to_string()).unwrap();
        assert!(memory::list(&a.cfg, &a.kb, "reading").is_err());
        a.reject("reading", Action::Add(draft("拒绝覆盖")));
    }
    fs::remove_file(a.file()).unwrap();
    fs::create_dir(a.file()).unwrap();
    assert!(memory::list(&a.cfg, &a.kb, "reading").is_err());
    a.reject("reading", Action::Forget(item.id));
    assert!(a.file().is_dir());
}

#[test]
fn lifecycle_format_tracks_stored_metadata_and_rejects_forged_inspections() {
    let a = Archive::new();
    let read = || serde_json::from_slice::<Value>(&fs::read(a.file()).unwrap()).unwrap();
    let rule = a.edit(Action::Add(Draft {
        kind: Kind::Rule,
        ..draft("需要校验")
    }));
    let legacy = read();
    assert_eq!(legacy["version"], 1);
    for field in ["decay_type", "enforcement"] {
        assert!(legacy["entries"][0].get(field).is_none());
    }
    fs::write(a.project.join("check.rs"), "fn checked() {}").unwrap();
    let link = || Action::Enforce {
        id: rule.id.clone(),
        kind: EnforcementKind::Test,
        target: "check.rs".into(),
        symbol: Some("checked".into()),
    };
    a.edit(link());
    let linked = read();
    assert_eq!(linked["version"], 2);
    assert_eq!(linked["entries"][0]["status"], "active");
    for field in ["disposition", "enforcement_state"] {
        assert!(linked["entries"][0].get(field).is_none());
    }
    for (field, bad) in [
        ("kind", json!("preference")),
        ("decay_type", json!("fiction")),
        ("status", json!("enforced")),
        ("disposition", json!("enforced")),
        ("enforcement_state", json!("unchanged")),
    ] {
        let mut damaged = linked.clone();
        damaged["entries"][0][field] = bad;
        fs::write(a.file(), damaged.to_string()).unwrap();
        assert!(memory::list(&a.cfg, &a.kb, "reading").is_err(), "{field}");
        a.reject("reading", Action::Revoke(rule.id.clone()));
    }
    for field in ["target", "symbol", "kind", "sha256"] {
        let mut damaged = linked.clone();
        damaged["entries"][0]["enforcement"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(
            memory::validate(damaged.to_string().as_bytes()).is_err(),
            "{field}"
        );
    }
    let mut downgraded = linked.clone();
    downgraded["version"] = json!(1);
    assert!(memory::validate(downgraded.to_string().as_bytes()).is_err());
    fs::write(a.file(), linked.to_string()).unwrap();
    a.edit(Action::Unenforce(rule.id.clone()));
    assert_eq!(read()["version"], 1);
    a.edit(link());
    let replacement = a.edit(Action::Replace(rule.id.clone(), draft("改用新方案")));
    assert!(replacement.enforcement.is_none());
    let history = read();
    assert_eq!(history["version"], 2);
    assert_eq!(history["entries"][0]["status"], "superseded");
    assert_eq!(
        history["entries"][0]["enforcement"],
        linked["entries"][0]["enforcement"]
    );
    a.edit(Action::Forget(rule.id));
    assert_eq!(read()["version"], 1);
    a.edit(Action::Add(Draft {
        key: "runtime".into(),
        decay_type: DecayType::Reality,
        ..draft("运行环境")
    }));
    assert_eq!(read()["version"], 2);
}
