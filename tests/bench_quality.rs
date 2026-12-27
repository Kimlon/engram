use regex::Regex;
use std::process::Command;
use tempfile::TempDir;

#[test]
fn fixed_quality_cases_are_independent_of_benchmark_size_and_user_config() {
    let dir = TempDir::new().unwrap();
    let user_kb = dir.path().join("user-kb");
    let timings = Regex::new(r"([0-9]+(?:\.[0-9]+)?) ms").unwrap();
    for (n, legacy, queries) in [("2", "2/2", 2), ("8", "5/5", 5)] {
        let output = Command::new(env!("CARGO_BIN_EXE_engram"))
            .env("ENGRAM_CONFIG", dir.path().join("missing.json"))
            .env("ENGRAM_KB", &user_kb)
            .args(["bench", "--sessions", n])
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!user_kb.exists());
        assert!(stdout.contains(&format!("Engram Benchmark ({n} sessions)")));
        assert!(stdout.contains(&format!("Top-5 命中率 {legacy}")));
        assert!(stdout.contains("无命中检索中位数"));
        let stage = |prefix: &str| {
            let mut rows = stdout.lines().filter(|line| line.starts_with(prefix));
            let line = rows
                .next()
                .unwrap_or_else(|| panic!("missing {prefix} in {stdout}"));
            assert!(rows.next().is_none(), "duplicate {prefix} in {stdout}");
            let values = timings
                .captures_iter(line)
                .map(|cap| cap[1].parse::<f64>().unwrap())
                .collect::<Vec<_>>();
            (line, values)
        };
        assert_eq!(stage("测试数据生成 ").1.len(), 1);
        let (build, elapsed) = stage("全量建库耗时 ");
        assert!(build.contains("零变更刷新耗时 "));
        assert_eq!(elapsed.len(), 2);
        assert!(elapsed[0] >= stage("冷启动全量构建").1[0]);
        assert!(elapsed[1] >= stage("增量零变更刷新").1[0]);
        let (search, elapsed) = stage("命中检索合计 ");
        assert!(search.contains(&format!("（{queries} 次） ｜ 未命中检索合计 ")));
        assert!(search.ends_with("（6 次）"));
        assert_eq!(elapsed.len(), 2);
        // Original means include result checks. At least two of the three
        // measured misses in each group take as long as their median.
        // Allow for displayed precision, without setting a speed threshold.
        let mean = stage("FTS5 BM25 + 同义词召回平均延迟").1[0];
        let medians = stage("无命中检索中位数").1;
        assert!(elapsed[0] <= (mean + 0.007) * f64::from(queries));
        assert!(elapsed[1] + 0.021 >= 2.0 * (medians[0] + medians[1]));
        let advanced = stdout
            .lines()
            .find(|line| line.contains("Hit@1"))
            .expect("benchmark did not run the independent quality cases");
        for check in [
            "Hit@1 7/7",
            "MRR@5 1.000",
            "时间线证据 7/7",
            "接续证据 7/7",
            "工作区隔离=true",
            "无答案 2/2",
        ] {
            assert!(advanced.contains(check), "{advanced} missing {check}");
        }
    }
}
