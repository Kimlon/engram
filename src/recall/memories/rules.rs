//! Compare a single, explicitly selected project file. A proposed insertion
//! contains the user's quote only, never surrounding lines from the project.
use super::{normalize, unbullet};
use crate::inspect::{ProjectFile, ProjectText};
use anyhow::{ensure, Result};
use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;

#[derive(Serialize)]
pub struct RuleReview {
    pub target: String,
    pub status: &'static str,
    pub diff: Option<String>,
}

pub(super) struct RuleFile {
    target: String,
    lines: Option<HashSet<String>>,
    // Zero-context hunk header and the target's line ending.
    append: Option<(String, &'static str)>,
}

impl RuleFile {
    pub(super) fn load(root: &Path, target: &str) -> Result<Self> {
        let file = ProjectFile::new(target)?;
        ensure!(
            matches!(target.rsplit('/').next(), Some("AGENTS.md" | "SKILL.md")),
            "expected a project-relative AGENTS.md or SKILL.md"
        );
        let mut result = Self {
            target: target.to_owned(),
            lines: None,
            append: None,
        };
        match file.read(root)? {
            ProjectText::File(text) => result.index(&text, false),
            ProjectText::Missing {
                parent_exists: true,
            } => result.index("", true),
            ProjectText::Missing { .. } | ProjectText::Unavailable => {}
        }
        Ok(result)
    }

    fn index(&mut self, text: &str, create: bool) {
        let mut lines = HashSet::new();
        let mut frontmatter = false;
        let mut comment = false;
        let mut fence: Option<(char, usize)> = None;
        for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let s = line.trim();
            if i == 0 && s == "---" {
                frontmatter = true;
                continue;
            }
            if frontmatter {
                frontmatter = !matches!(s, "---" | "...");
                continue;
            }
            if let Some((marker, size)) = fence {
                if s.len() >= size && s.trim_matches(marker).is_empty() {
                    fence = None;
                }
                continue;
            }
            if !comment && (line.starts_with("    ") || line.starts_with('\t')) {
                continue;
            }
            let rule = unbullet(s);
            if !comment && (rule.starts_with("```") || rule.starts_with("~~~")) {
                let marker = rule.as_bytes()[0] as char;
                fence = Some((marker, rule.len() - rule.trim_start_matches(marker).len()));
                continue;
            }
            if comment || rule.contains("<!--") {
                let mut rest = rule;
                while let Some((_, tail)) = rest.split_once(if comment { "-->" } else { "<!--" }) {
                    comment = !comment;
                    rest = tail;
                }
                continue;
            }
            if !rule.is_empty() {
                lines.insert(normalize(s));
            }
        }
        self.lines = Some(lines);
        // Without a final newline, an exact patch would have to repeat the
        // last private line. Also decline ambiguous Markdown insertion points.
        if frontmatter
            || comment
            || fence.is_some()
            || (text.trim().is_empty() && self.target.ends_with("SKILL.md"))
        {
            return;
        }
        let ending = if text.is_empty() || (!text.contains('\r') && text.ends_with('\n')) {
            "\n"
        } else if text
            .split_inclusive('\n')
            .all(|line| line.ends_with("\r\n"))
        {
            "\r\n"
        } else {
            return;
        };
        let from = if create {
            "/dev/null".to_owned()
        } else {
            format!("a/{}", self.target)
        };
        let n = text.lines().count();
        let header = format!(
            "--- {from}\n+++ b/{}\n@@ -{n},0 +{},1 @@\n",
            self.target,
            n + 1
        );
        self.append = Some((header, ending));
    }

    pub(super) fn review(&self, text: &str) -> RuleReview {
        let rule = unbullet(text.trim());
        let status = match &self.lines {
            None => "unavailable",
            Some(lines) if lines.contains(&normalize(text)) => "matched",
            Some(_) => "not_found",
        };
        let diff = self
            .append
            .as_ref()
            .filter(|_| {
                status == "not_found"
                    && !rule.is_empty()
                    && !rule.chars().any(char::is_control)
                    && !rule.contains("<!--")
            })
            .map(|(header, ending)| format!("{header}+- {rule}{ending}"));
        RuleReview {
            target: self.target.clone(),
            status,
            diff,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::MAX_PROJECT_BYTES;
    use std::fs;
    use tempfile::tempdir;

    const RULE: &str = "每次修改后必须运行回归测试。";

    #[test]
    fn missing_targets_never_create_a_file_or_an_incomplete_skill() {
        let root = tempdir().unwrap();
        let review = |name| RuleFile::load(root.path(), name).unwrap().review(RULE);
        let agents = review("AGENTS.md");
        assert_eq!(agents.status, "not_found");
        assert_eq!(
            agents.diff.unwrap(),
            format!("--- /dev/null\n+++ b/AGENTS.md\n@@ -0,0 +1,1 @@\n+- {RULE}\n")
        );
        let skill = review("SKILL.md");
        assert_eq!(skill.status, "not_found");
        assert!(skill.diff.is_none());
        assert_eq!(review("missing/AGENTS.md").status, "unavailable");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn direct_match_skips_examples_and_the_diff_preserves_crlf_without_copying_context() {
        let root = tempdir().unwrap();
        let target = ".agents/skills/example/SKILL.md";
        let path = root.path().join(target);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = [
            "\u{feff}---",
            RULE,
            "...",
            "# 私有标题",
            "~~~md",
            RULE,
            "~~~",
            "````",
            "```",
            RULE,
            "````",
            "<!--",
            RULE,
            "-->",
            "    每次修改后必须运行回归测试。",
            "*  始终使用  Rust。",
            "",
        ]
        .join("\r\n");
        fs::write(&path, &original).unwrap();
        let file = RuleFile::load(root.path(), target).unwrap();
        let found = file.review("始终使用 Rust");
        assert_eq!(found.status, "matched");
        assert!(found.diff.is_none());
        let missing = file.review(RULE);
        assert_eq!(missing.target, target);
        assert_eq!(missing.status, "not_found");
        assert_eq!(
            missing.diff.unwrap(),
            format!("--- a/{target}\n+++ b/{target}\n@@ -16,0 +17,1 @@\n+- {RULE}\r\n")
        );
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn uncertain_insertions_still_allow_whole_line_matches() {
        let root = tempdir().unwrap();
        let path = root.path().join("AGENTS.md");
        for suffix in ["", "\n```md\n", "\n<!--\n", "\r\n\n"] {
            fs::write(&path, format!("+ {RULE}{suffix}")).unwrap();
            let file = RuleFile::load(root.path(), "AGENTS.md").unwrap();
            assert_eq!(file.review(RULE).status, "matched");
            let partial = file.review("必须运行回归测试。");
            assert_eq!(partial.status, "not_found");
            assert!(partial.diff.is_none(), "{suffix:?}");
        }
        fs::write(&path, format!("---\n{RULE}\n")).unwrap();
        let open = RuleFile::load(root.path(), "AGENTS.md")
            .unwrap()
            .review(RULE);
        assert_eq!(open.status, "not_found");
        assert!(open.diff.is_none());
        fs::write(&path, "# Rules\n").unwrap();
        let file = RuleFile::load(root.path(), "AGENTS.md").unwrap();
        assert!(file.review("禁止分行\n+ 另一行").diff.is_none());
        assert_eq!(
            file.review(&format!("- {RULE}")).diff.unwrap(),
            format!("--- a/AGENTS.md\n+++ b/AGENTS.md\n@@ -1,0 +2,1 @@\n+- {RULE}\n")
        );
    }

    #[test]
    fn invalid_targets_are_rejected_and_unreadable_files_are_not_treated_as_absent() {
        let root = tempdir().unwrap();
        for name in [
            "../AGENTS.md",
            "/AGENTS.md",
            "sub/../SKILL.md",
            "a/./AGENTS.md",
            "a//SKILL.md",
            "a\\AGENTS.md",
            "C:/SKILL.md",
            "a\n/AGENTS.md",
            "README.md",
            "AGENTS.md/",
        ] {
            assert!(RuleFile::load(root.path(), name).is_err(), "{name:?}");
        }
        let path = root.path().join("AGENTS.md");
        let check_unavailable = |dir: &Path| {
            let review = RuleFile::load(dir, "AGENTS.md").unwrap().review(RULE);
            assert_eq!(review.status, "unavailable");
            assert!(review.diff.is_none());
        };
        check_unavailable(&root.path().join("offline"));
        for bytes in [
            vec![0xff],
            vec![0],
            b"a\rb\r\n".to_vec(),
            vec![b'x'; MAX_PROJECT_BYTES as usize + 1],
        ] {
            fs::write(&path, bytes).unwrap();
            check_unavailable(root.path());
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(path).unwrap();
        check_unavailable(root.path());
    }

    #[cfg(unix)]
    #[test]
    fn directory_and_file_symlinks_are_rejected_even_inside_the_project() {
        use std::os::unix::fs::symlink;
        let root = tempdir().unwrap();
        let folder = root.path().join("real");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("AGENTS.md"), RULE).unwrap();
        symlink(&folder, root.path().join("alias")).unwrap();
        symlink(folder.join("AGENTS.md"), root.path().join("SKILL.md")).unwrap();
        for name in ["alias/AGENTS.md", "SKILL.md"] {
            assert!(RuleFile::load(root.path(), name).is_err());
        }
    }
}
