//! Only inspect the requested checkout and Git's own registry. Never probe
//! directories taken from a transcript or infer peers by basename.
use crate::config::workspace_root;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;

// The CLI and stdio handlers are synchronous. Nested evaluation calls share
// the outer snapshot. Drop it on every return, including a caught MCP panic.
type Registries = HashMap<PathBuf, Option<Rc<Vec<String>>>>;

#[derive(Default)]
struct Snapshot {
    by_path: HashMap<String, Option<Checkouts>>,
    registries: Registries,
}

thread_local! {
    static SNAPSHOT: RefCell<Option<Snapshot>> = const { RefCell::new(None) };
}

/// Reuse validated Git registries only during one synchronous history request.
pub fn with_worktree_snapshot<T>(run: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            SNAPSHOT.set(None);
        }
    }
    if SNAPSHOT.with_borrow(Option::is_some) {
        return run();
    }
    SNAPSHOT.set(Some(Snapshot::default()));
    let _reset = Reset;
    run()
}

fn directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn line(file: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(file).ok()?;
    if !meta.is_file() || meta.len() > 8192 {
        return None;
    }
    let mut text = String::new();
    fs::File::open(file)
        .ok()?
        .take(8193)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 != meta.len() {
        return None;
    }
    text.truncate(text.trim_end_matches(['\r', '\n']).len());
    (!text.is_empty() && !text.chars().any(char::is_control)).then_some(text)
}

fn valid_head(admin: &Path) -> bool {
    line(&admin.join("HEAD")).is_some_and(|head| {
        if let Some(name) = head.strip_prefix("ref: refs/") {
            return !name.is_empty() && !name.contains(' ') && !name.contains("..");
        }
        matches!(head.len(), 40 | 64) && head.bytes().all(|c| c.is_ascii_hexdigit())
    })
}

fn pointer(file: &Path, prefix: &str) -> Option<PathBuf> {
    let text = line(file)?;
    let value = text.strip_prefix(prefix)?;
    if value.is_empty() {
        return None;
    }
    let target = file.parent()?.join(value);
    if fs::symlink_metadata(&target).ok()?.is_symlink() {
        return None;
    }
    target.canonicalize().ok()
}

// Check both directions. A copied .git file or a stale registration alone
// must never grant the copied directory the original project's history.
fn checkout(admin: &Path, common: &Path) -> Option<PathBuf> {
    if !directory(admin) || !valid_head(admin) || pointer(&admin.join("commondir"), "")? != common {
        return None;
    }
    let marker = pointer(&admin.join("gitdir"), "")?;
    if marker.file_name()? != ".git" || pointer(&marker, "gitdir: ")? != admin {
        return None;
    }
    Some(marker.parent()?.to_owned())
}

fn normalized(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    #[cfg(windows)]
    let raw = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    #[cfg(not(windows))]
    if raw.contains('\\') {
        return None;
    }
    if path.parent().is_none() || raw.trim() != raw || raw.chars().any(char::is_control) {
        return None;
    }
    workspace_root(raw)
}

// A bare repository may itself be named ".git". Its parent is not a
// checkout. Read both files explicitly: implicit Git discovery can skip
// config.worktree or even pick a parent repo when metadata is incomplete.
fn conventional_main(root: &Path) -> Option<bool> {
    for name in ["config", "config.worktree"] {
        let file = root.join(".git").join(name);
        match fs::symlink_metadata(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_file() => {}
            _ => return None,
        }
        let out = crate::inspect::git(root)?
            .args(["config", "--file"])
            .arg(file)
            .args([
                "--includes",
                "--type=bool",
                "--get-regexp",
                r"^core\.(bare|worktree)$",
            ])
            .output()
            .ok()?;
        // Exit 1 means no matching key. Reject all core.worktree overrides.
        match out.status.code() {
            Some(1) if out.stdout.is_empty() => continue,
            Some(0)
                if std::str::from_utf8(&out.stdout)
                    .ok()?
                    .lines()
                    .all(|line| line == "core.bare false") =>
            {
                continue
            }
            _ => return Some(false),
        }
    }
    Some(true)
}

#[derive(Clone)]
pub(super) struct Checkouts {
    pub current: String,
    pub roots: Rc<Vec<String>>,
}

pub(super) fn checkouts(root: &str) -> Option<Checkouts> {
    SNAPSHOT.with_borrow_mut(|slot| {
        let Some(cache) = slot else {
            return discover(root, &mut HashMap::new());
        };
        cache
            .by_path
            .entry(root.to_owned())
            .or_insert_with(|| discover(root, &mut cache.registries))
            .clone()
    })
}

fn discover(root: &str, registries: &mut Registries) -> Option<Checkouts> {
    let dir = Path::new(root);
    if !dir.is_absolute() || root.starts_with("//") {
        return None;
    }
    let marker = dir.join(".git");
    let (common, physical) = if directory(&marker) {
        if !directory(&marker.join("worktrees")) {
            return None;
        }
        let common = marker.canonicalize().ok()?;
        let physical = common.parent()?.to_owned();
        (common, physical)
    } else {
        let admin = pointer(&marker, "gitdir: ")?;
        let registry = admin.parent()?;
        let common = registry.parent()?;
        let physical = dir.canonicalize().ok()?;
        if registry.file_name()? != "worktrees" || checkout(&admin, common)? != physical {
            return None;
        }
        (common.to_owned(), physical)
    };
    let current = normalized(&physical)?;
    let roots = registries
        .entry(common)
        .or_insert_with_key(|dir| registered_roots(dir).map(Rc::new))
        .clone()?;
    // Only an enumerated checkout can expand the caller's scope. The query
    // spelling may differ due to a symlink or a case-insensitive filesystem.
    roots
        .contains(&current)
        .then_some(Checkouts { current, roots })
}

fn registered_roots(common: &Path) -> Option<Vec<String>> {
    let registry = common.join("worktrees");
    if common.file_name()? != ".git"
        || !directory(&registry)
        || !directory(&common.join("objects"))
        || !directory(&common.join("refs"))
        || !valid_head(common)
        || common.join("commondir").exists()
    {
        return None;
    }
    let main = common.parent()?;
    if !conventional_main(main)? {
        return None;
    }
    let mut roots = vec![normalized(main)?];
    for entry in fs::read_dir(registry).ok()?.flatten() {
        if let Some(peer) = checkout(&entry.path(), common).and_then(|p| normalized(&p)) {
            roots.push(peer);
        }
    }
    roots.sort_unstable();
    roots.dedup();
    Some(roots)
}
