use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::extract::est_tokens;
use engram::recall::{project_context, run_search, show_session_configured, SearchOptions};
use serde_json::{json, Value};
use std::{fs, path::Path};
use tempfile::TempDir;

const PROJECT: &str = "/work/atlas";
const BUDGET: usize = 1200;

fn session(dir: &Path, id: &str, cwd: &str, order: u64, turns: &[(&str, &str)]) {
    let start = 1_765_000_000 + order * 60;
    let meta = json!({"type":"session_meta","timestamp":start,
        "payload":{"session_id":id,"cwd":cwd}});
    let mut lines = vec![meta.to_string()];
    for (index, &(kind, text)) in turns.iter().enumerate() {
        let payload = if kind == "user" {
            json!({"type":"message","role":"user","content":text})
        } else {
            json!({"type":"message","role":"assistant","phase":kind,"content":text})
        };
        let item =
            json!({"type":"response_item","timestamp":start+index as u64+1,"payload":payload});
        lines.push(item.to_string());
    }
    fs::write(
        dir.join(format!("rollout-{id}.jsonl")),
        lines.join("\n") + "\n",
    )
    .unwrap();
}

fn archive(seed: impl FnOnce(&Path)) -> (TempDir, Config) {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    seed(&src);
    let cfg = Config {
        kb_root: dir.path().to_string_lossy().into_owned(),
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: src.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    };
    let build = run_build(&cfg, dir.path(), &BuildOptions::default()).unwrap();
    assert_eq!(build.files_failed, 0, "{:?}", build.warnings);
    (dir, cfg)
}

fn options(query: &str, limit: usize) -> SearchOptions {
    SearchOptions {
        query: query.into(),
        cwd: Some(PROJECT.into()),
        limit,
        ..SearchOptions::default()
    }
}

fn context(cfg: &Config, query: &str, limit: usize) -> Value {
    let report =
        project_context(cfg, Path::new(&cfg.kb_root), &options(query, limit), BUDGET).unwrap();
    serde_json::to_value(report).unwrap()["sessions"].take()
}

#[test]
fn snippet_favors_the_final_answer_over_repeated_progress() {
    let (dir, cfg) = archive(|src| {
        let turns = [
            ("user", "缓存有效期是多少？"),
            ("commentary", "正在查看 CacheTTL 的配置。"),
            ("commentary", "正在核对 CacheTTL 的单位。"),
            ("final_answer", "CacheTTL 的有效期是十五分钟。"),
        ];
        session(src, "cache", PROJECT, 0, &turns);
    });
    let (hits, _, _) = run_search(&cfg, dir.path(), &options("CacheTTL", 1)).unwrap();
    assert!(hits[0].snippet.contains("十五分钟"), "{hits:?}");
    assert_eq!(
        hits[0].match_location.as_deref(),
        Some("assistant #2 @ char 0")
    );
}

#[test]
fn timeline_reaches_the_answer_to_the_matched_prompt_across_progress_messages() {
    let (dir, cfg) = archive(|src| {
        let turns = [
            ("user", "AtlasQueueLimit 的上限是多少？"),
            ("commentary", "正在查找定义。"),
            ("commentary", "正在读取配置。"),
            ("commentary", "正在对比默认值。"),
            ("commentary", "正在运行测试。"),
            ("commentary", "正在检查输出。"),
            ("final_answer", "每批最多三百条。"),
            ("user", "日志保留多久？"),
            ("final_answer", "日志保留七天。"),
        ];
        session(src, "queue", PROJECT, 0, &turns);
    });
    let text = show_session_configured(
        &cfg,
        dir.path(),
        "codex:queue",
        "timeline",
        Some("AtlasQueueLimit"),
        BUDGET,
    )
    .unwrap()
    .unwrap();
    assert!(est_tokens(&text) <= BUDGET);
    let question = text.find("AtlasQueueLimit").expect("missing question");
    let answer = text.find("每批最多三百条").expect("missing answer");
    assert!(question < answer, "{text}");
}

#[test]
fn project_context_considers_corrections_before_applying_the_session_limit() {
    let (_dir, cfg) = archive(|src| {
        let guide = [
            ("user", "AtlasLaunch"),
            ("final_answer", "AtlasLaunch 是启动开关。"),
        ];
        for i in 0..5 {
            session(src, &format!("guide-{i}"), PROJECT, i, &guide);
        }
        let revision = [
            ("user", "复查启动配置。"),
            ("final_answer", "检查完毕。"),
            ("user", "改一下，AtlasLaunch 默认关闭。"),
            ("final_answer", "收到。"),
        ];
        session(src, "revision", PROJECT, 5, &revision);
        let outside = [
            ("user", "改一下，AtlasLaunch 默认开启。"),
            ("final_answer", "收到。"),
        ];
        session(src, "outside", "/work/atlas-demo", 6, &outside);
    });
    let sessions = context(&cfg, "AtlasLaunch", 1);
    assert_eq!(sessions.as_array().unwrap().len(), 1);
    assert_eq!(sessions[0]["session_id"], "codex:revision", "{sessions}");
    let evidence = sessions[0]["evidence"].as_array().unwrap();
    assert!(
        evidence.iter().any(|e| {
            e["kind"] == "user_update" && e["text"].as_str().unwrap().contains("默认关闭")
        }),
        "{sessions}"
    );
}

#[test]
fn a_shared_topic_alone_cannot_promote_an_unrelated_correction_over_an_identifier() {
    let (_dir, cfg) = archive(|src| {
        let router = [
            ("user", "AtlasRouter 延迟是多少？"),
            ("final_answer", "AtlasRouter 延迟控制在五十毫秒内。"),
        ];
        session(src, "router", PROJECT, 0, &router);
        let other = [
            ("user", "改一下，上传延迟改为一秒。"),
            ("final_answer", "收到。"),
        ];
        session(src, "other", PROJECT, 1, &other);
    });
    let sessions = context(&cfg, "AtlasRouter 延迟", 2);
    assert_eq!(sessions[0]["session_id"], "codex:router", "{sessions}");
}

#[test]
fn timeline_links_distant_revisions_and_never_borrows_a_later_tasks_answer() {
    let (dir, cfg) = archive(|src| {
        session(
            src,
            "change",
            PROJECT,
            0,
            &[
                ("user", "AtlasBuffer 初始方案是什么？"),
                ("final_answer", "最终决定，AtlasBuffer 先用六个槽位。"),
                ("user", "另外的构建状态呢？"),
                ("final_answer", "已经完成。"),
                ("user", "日志保留周期呢？"),
                ("final_answer", "三十天。"),
                ("user", "改一下，AtlasBuffer 应该用十二个槽位。"),
                ("final_answer", "收到。"),
                ("user", "另一个不相关的修复呢？"),
                ("final_answer", "已经修复了 unrelated_tag。"),
            ],
        );
    });
    let text = show_session_configured(
        &cfg,
        dir.path(),
        "codex:change",
        "timeline",
        Some("AtlasBuffer 初始方案"),
        BUDGET,
    )
    .unwrap()
    .unwrap();
    let earlier = text.find("六个槽位").expect("earlier decision");
    let later = text.find("十二个槽位").expect("distant correction");
    assert!(earlier < later && !text.contains("unrelated_tag"), "{text}");
    assert!(est_tokens(&text) <= BUDGET);
}

#[test]
fn relevant_correction_is_visible_before_a_newer_unrelated_change_in_one_session() {
    let (_dir, cfg) = archive(|src| {
        session(
            src,
            "two",
            PROJECT,
            0,
            &[
                ("user", "改一下，AtlasLaunch 默认关闭。"),
                ("final_answer", "已确认调整。"),
                ("user", "改一下，LogStream 默认启用。"),
                ("final_answer", "收到。"),
            ],
        );
    });
    let sessions = context(&cfg, "AtlasLaunch", 1);
    let evidence = &sessions[0]["evidence"][0];
    assert_eq!(evidence["kind"], "user_update");
    assert!(
        evidence["text"].as_str().unwrap().contains("默认关闭"),
        "{evidence}"
    );
}

#[test]
fn a_different_request_ends_the_search_for_a_delayed_reply() {
    let (dir, cfg) = archive(|src| {
        session(
            src,
            "boundary",
            PROJECT,
            0,
            &[
                ("user", "AuditQueue 怎么实现？"),
                ("commentary", "准备查询。"),
                ("commentary", "正在检查。"),
                ("commentary", "稍等。"),
                ("commentary", "继续。"),
                ("user", "改聊别的事情。"),
                ("final_answer", "different_answer_1739"),
            ],
        );
    });
    let text = show_session_configured(
        &cfg,
        dir.path(),
        "codex:boundary",
        "timeline",
        Some("AuditQueue"),
        BUDGET,
    )
    .unwrap()
    .unwrap();
    assert!(
        text.contains("AuditQueue") && !text.contains("different_answer_1739"),
        "{text}"
    );
    assert!(!context(&cfg, "AuditQueue", 1)[0]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "answer" && e["text"] == "different_answer_1739"));
}
