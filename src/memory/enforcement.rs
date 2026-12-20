//! A user-selected implementation or check. Only compare the saved file
//! fingerprint and optional literal symbol. Never run the project.
use crate::inspect::{ProjectFile, ProjectText};
use crate::redact::Redactor;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum EnforcementKind {
    Code,
    Test,
    Lint,
    Ci,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnforcementState {
    Unchanged,
    Changed,
    Missing,
    Unavailable,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enforcement {
    pub kind: EnforcementKind,
    pub target: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub symbol: Option<String>,
    pub sha256: String,
}

fn identifier(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn pointer<'a>(target: &'a str, symbol: Option<&str>) -> Result<ProjectFile<'a>> {
    if let Some(name) = symbol {
        ensure!(
            name.len() <= 128
                && name.starts_with(identifier)
                && name.ends_with(identifier)
                && name.chars().all(|c| identifier(c) || "-.:/".contains(c))
                && Redactor::scan(name).is_empty(),
            "expected a non-sensitive literal symbol of at most 128 bytes"
        );
    }
    ProjectFile::new(target)
}

fn located(text: &str, symbol: Option<&str>) -> bool {
    symbol.is_none_or(|name| {
        text.match_indices(name).any(|(i, _)| {
            !text[..i].ends_with(identifier) && !text[i + name.len()..].starts_with(identifier)
        })
    })
}

fn fingerprint(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

impl Enforcement {
    pub fn capture(
        cwd: &str,
        kind: EnforcementKind,
        target: String,
        symbol: Option<String>,
    ) -> Result<Self> {
        let file = pointer(&target, symbol.as_deref())?;
        let ProjectText::File(text) = file.read(Path::new(cwd))? else {
            anyhow::bail!("expected a readable project text file up to 256 KiB");
        };
        ensure!(
            !text.trim_start_matches('\u{feff}').trim().is_empty(),
            "empty enforcement target"
        );
        ensure!(
            located(&text, symbol.as_deref()),
            "enforcement symbol not found"
        );
        Ok(Self {
            kind,
            target,
            symbol,
            sha256: fingerprint(&text),
        })
    }

    fn checked_file(&self) -> Result<ProjectFile<'_>> {
        ensure!(
            self.sha256.len() == 64
                && self
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')),
            "invalid enforcement fingerprint"
        );
        pointer(&self.target, self.symbol.as_deref())
    }

    /// Structural checks must also work when the project is offline.
    pub fn validate(&self) -> Result<()> {
        self.checked_file().map(|_| ())
    }

    pub fn state(&self, cwd: &str) -> EnforcementState {
        match self
            .checked_file()
            .and_then(|file| file.read(Path::new(cwd)))
        {
            Ok(ProjectText::File(text)) => {
                if !text.trim_start_matches('\u{feff}').trim().is_empty()
                    && self.sha256 == fingerprint(&text)
                    && located(&text, self.symbol.as_deref())
                {
                    EnforcementState::Unchanged
                } else {
                    EnforcementState::Changed
                }
            }
            Ok(ProjectText::Missing { .. }) => EnforcementState::Missing,
            Ok(ProjectText::Unavailable) | Err(_) => EnforcementState::Unavailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::EnforcementState::*;
    use super::*;
    use crate::inspect::MAX_PROJECT_BYTES;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn captures_bytes_and_symbol_without_copying_source_or_refreshing_the_baseline() {
        let dir = tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        let target = "tests/check.rs";
        let path = dir.path().join(target);
        let capture = |name: &str| {
            Enforcement::capture(cwd, EnforcementKind::Test, target.into(), Some(name.into()))
        };
        fs::create_dir(path.parent().unwrap()).unwrap();
        let original = "fn run_gate() { private_body(); }\r\n";
        fs::write(&path, original).unwrap();
        for name in ["Run_gate", "run", "gate", "not_present"] {
            let err = capture(name).unwrap_err().to_string();
            assert!(!err.contains("private_body") && !err.contains(name));
        }
        let mut pointer = capture("run_gate").unwrap();
        let snapshot = serde_json::to_string(&pointer).unwrap();
        assert!(!snapshot.contains("private_body"));
        assert_eq!(pointer.state(cwd), Unchanged);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        fs::write(&path, original.replace("\r\n", "\n")).unwrap();
        assert_eq!(pointer.state(cwd), Changed);
        fs::write(&path, "fn run_gate() {}").unwrap();
        assert_eq!(pointer.state(cwd), Changed);
        fs::remove_file(&path).unwrap();
        assert_eq!(pointer.state(cwd), Missing);
        fs::remove_dir(path.parent().unwrap()).unwrap();
        assert_eq!(pointer.state(cwd), Missing);
        assert_eq!(pointer.state(path.to_str().unwrap()), Unavailable);
        pointer.validate().unwrap();
        assert_eq!(serde_json::to_string(&pointer).unwrap(), snapshot);
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, original).unwrap();
        assert_eq!(pointer.state(cwd), Unchanged);
        pointer.symbol = Some("different".into());
        assert_eq!(pointer.state(cwd), Changed);
    }

    #[test]
    fn validates_persisted_pointers_even_without_a_project() {
        let mut pointer = Enforcement {
            kind: EnforcementKind::Lint,
            target: "lint.toml".into(),
            symbol: Some("clippy::unwrap_used".into()),
            sha256: "a".repeat(64),
        };
        let mut json = serde_json::to_value(&pointer).unwrap();
        let decoded: Enforcement = serde_json::from_value(json.clone()).unwrap();
        decoded.validate().unwrap();
        json["command"] = "extra".into();
        assert!(serde_json::from_value::<Enforcement>(json).is_err());
        for bad in ["a".repeat(63), "A".repeat(64), "z".repeat(64)] {
            pointer.sha256 = bad;
            assert!(pointer.validate().is_err());
        }
        pointer.sha256 = "a".repeat(64);
        for bad in [
            "",
            "a b",
            "a\nb",
            "a.*",
            "../x",
            "x;run",
            "x()",
            "password=example1234",
            &"x".repeat(129),
        ] {
            pointer.symbol = Some(bad.into());
            assert!(pointer.validate().is_err(), "{bad:?}");
        }
        pointer.symbol = None;
        for bad in [
            "",
            "../x",
            "/absolute",
            "C:/test",
            "dir\\file",
            "dir/./file",
            "a//b",
            "a/../b",
            "a\nb",
            "a./b",
            "password=example1234",
            &"x".repeat(513),
        ] {
            pointer.target = bad.into();
            assert!(pointer.validate().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_regular_bounded_utf8_text_can_hide_a_rule() {
        let dir = tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        let path = dir.path().join("ci.yml");
        let capture = || Enforcement::capture(cwd, EnforcementKind::Ci, "ci.yml".into(), None);
        assert!(capture().is_err());
        assert!(!path.exists());
        fs::write(&path, vec![b'x'; MAX_PROJECT_BYTES as usize]).unwrap();
        let pointer = capture().unwrap();
        assert_eq!(pointer.state(cwd), Unchanged);
        for bytes in [vec![], "\u{feff} \n".as_bytes().to_vec()] {
            fs::write(&path, bytes).unwrap();
            assert!(capture().is_err());
            assert_eq!(pointer.state(cwd), Changed);
        }
        for bytes in [
            vec![0xff],
            vec![0],
            vec![b'x'; MAX_PROJECT_BYTES as usize + 1],
        ] {
            fs::write(&path, bytes).unwrap();
            assert!(capture().is_err());
            assert_eq!(pointer.state(cwd), Unavailable);
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(path).unwrap();
        assert!(capture().is_err());
        assert_eq!(pointer.state(cwd), Unavailable);
    }

    #[cfg(unix)]
    #[test]
    fn links_to_identical_files_cannot_keep_a_rule_hidden() {
        use std::os::unix::fs::symlink;
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let cwd = root.path().to_str().unwrap();
        let folder = root.path().join("src");
        let path = folder.join("lib.rs");
        let other = outside.path().join("lib.rs");
        let capture =
            || Enforcement::capture(cwd, EnforcementKind::Code, "src/lib.rs".into(), None);
        fs::create_dir(&folder).unwrap();
        fs::write(&path, "fn check() {}").unwrap();
        let pointer = capture().unwrap();
        fs::rename(&path, &other).unwrap();
        symlink(&other, &path).unwrap();
        assert!(capture().is_err());
        assert_eq!(pointer.state(cwd), Unavailable);
        fs::remove_file(path).unwrap();
        fs::remove_dir(&folder).unwrap();
        symlink(outside.path(), &folder).unwrap();
        assert!(capture().is_err());
        assert_eq!(pointer.state(cwd), Unavailable);
    }
}
