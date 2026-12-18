use std::process::Command;
use tempfile::TempDir;

#[test]
fn fixed_quality_cases_are_independent_of_benchmark_size_and_user_config() {
    let dir = TempDir::new().unwrap();
    let user_kb = dir.path().join("user-kb");
    for (n, legacy) in [("2", "2/2"), ("8", "5/5")] {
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
