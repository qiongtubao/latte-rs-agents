//! Reuse immutable inputs only within one book operation. No working tree
//! contents, publication receipts, failures or model decisions survive a run.
use super::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use tree_sitter::Tree;

#[derive(Default)]
struct Snapshot {
    files: VecDeque<(PathBuf, String, String, String)>,
    bytes: usize,
    trees: VecDeque<(String, [u8; 32], Tree)>,
}

tokio::task_local! {
    static CURRENT: RefCell<Snapshot>;
}

// Keep the large workflow future out of the parent resume future. Returning
// the scoped future directly also avoids another async state machine.
pub(crate) fn series<T>(run: impl Future<Output = T>) -> impl Future<Output = T> {
    CURRENT.scope(Default::default(), Box::pin(run))
}

pub(super) fn with_snapshot<T>(run: impl FnOnce() -> T) -> T {
    if CURRENT.try_with(|_| ()).is_ok() {
        run()
    } else {
        CURRENT.sync_scope(Default::default(), run)
    }
}

const FILE_LIMIT: usize = 64;
const BYTE_LIMIT: usize = 8 * 1024 * 1024;

impl Snapshot {
    fn lookup(
        &mut self,
        root: &Path,
        rev: &str,
        path: &str,
        limit: usize,
    ) -> Option<Result<String, String>> {
        let i = self
            .files
            .iter()
            .position(|(r, v, p, _)| r == root && v == rev && p == path)?;
        let entry = self.files.remove(i)?;
        let result = if entry.3.len() <= limit {
            Ok(entry.3.clone())
        } else {
            Err(format!("源码文件超过取证上限: {path}"))
        };
        self.files.push_back(entry);
        Some(result)
    }

    fn remember(&mut self, root: PathBuf, rev: &str, path: &str, text: &str) {
        if text.len() > BYTE_LIMIT {
            return;
        }
        while self.files.len() >= FILE_LIMIT || self.bytes + text.len() > BYTE_LIMIT {
            let Some((_, _, _, removed)) = self.files.pop_front() else {
                break;
            };
            self.bytes -= removed.len();
        }
        self.bytes += text.len();
        self.files
            .push_back((root, rev.into(), path.into(), text.into()));
    }
}

pub(super) fn read(
    cwd: &Path,
    revision: &str,
    path: &str,
    max_bytes: usize,
    load: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    if !matches!(revision.len(), 40 | 64) || CURRENT.try_with(|_| ()).is_err() {
        return load();
    }
    let Ok(root) = cwd.canonicalize() else {
        return load();
    };
    if let Some(hit) = CURRENT.with(|s| s.borrow_mut().lookup(&root, revision, path, max_bytes)) {
        return hit;
    }
    let text = load()?;
    if text.len() > max_bytes {
        return Err(format!("源码文件超过取证上限: {path}"));
    }
    CURRENT.with(|s| s.borrow_mut().remember(root, revision, path, &text));
    Ok(text)
}

// Different analyses may parse a whole file or a synthetic excerpt. Bind
// trees to the grammar and exact input bytes, never just a source path.
// Tree::clone is a shallow copy that can be edited independently.
pub(super) fn parse(lang: &str, raw: &str) -> Option<Tree> {
    let parse = || symbols::parser_for(lang).ok()?.parse(raw, None);
    if raw.len() > 256 * 1024 || CURRENT.try_with(|_| ()).is_err() {
        return parse();
    }
    let hash: [u8; 32] = ring::digest::digest(&ring::digest::SHA256, raw.as_bytes())
        .as_ref()
        .try_into()
        .ok()?;
    CURRENT.with(|s| {
        let mut snapshot = s.borrow_mut();
        let trees = &mut snapshot.trees;
        let entry = if let Some(i) = trees.iter().position(|(l, h, _)| l == lang && *h == hash) {
            trees.remove(i)?
        } else {
            if trees.len() >= 8 {
                trees.pop_front();
            }
            (lang.into(), hash, parse()?)
        };
        let tree = entry.2.clone();
        trees.push_back(entry);
        Some(tree)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn nested_reads_share_one_series_but_never_leak_to_another() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let rev = "a".repeat(40);
        let fetch = |cwd: &Path, revision: &str, path: &str, value: &str| {
            read(cwd, revision, path, 100, || Ok(value.to_owned())).unwrap()
        };
        series(async {
            let cwd = dir.path();
            assert!(read(cwd, &rev, "x.c", 10, || Err("missing".into())).is_err());
            assert_eq!(fetch(cwd, &rev, "x.c", "first"), "first");
            tokio::task::yield_now().await;
            with_snapshot(|| {
                assert_eq!(
                    read(cwd, &rev, "x.c", 5, || panic!("duplicate read")).unwrap(),
                    "first"
                );
                assert!(read(cwd, &rev, "x.c", 4, || panic!("limit bypass")).is_err());
            });
            assert_eq!(fetch(other.path(), &rev, "x.c", "other"), "other");
            assert_eq!(fetch(cwd, &"b".repeat(40), "x.c", "second"), "second");
            assert_eq!(fetch(cwd, &rev, "y.c", "y"), "y");
        })
        .await;
        series(async {
            assert_eq!(fetch(dir.path(), &rev, "x.c", "fresh"), "fresh");
        })
        .await;
    }

    #[test]
    fn pinned_files_keep_their_own_budget_and_ignore_working_tree_edits() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        std::fs::write(cwd.join("a.c"), "int x;").unwrap();
        git(cwd, &["add", "a.c"]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        let get = |limit| pinned_source_text(cwd, rev.trim(), "a.c", limit);
        with_snapshot(|| {
            assert!(get(5).is_err());
            assert_eq!(get(6).unwrap(), "int x;");
            std::fs::write(cwd.join("a.c"), "int y;").unwrap();
            assert!(get(5).is_err());
            assert_eq!(get(6).unwrap(), "int x;");
        });
    }

    #[test]
    fn bounded_storage_and_grammar_specific_trees() {
        with_snapshot(|| {
            let code = "int main() { return 1; }";
            let tree = parse("c", code).unwrap();
            assert!(!tree.root_node().has_error());
            assert!(parse("rust", code).unwrap().root_node().has_error());
            assert!(parse("c", "int main(").unwrap().root_node().has_error());
            assert!(!parse("c", code).unwrap().root_node().has_error());
            CURRENT.with(|state| {
                let mut s = state.borrow_mut();
                assert_eq!(s.trees.len(), 3);
                for i in 0..=FILE_LIMIT {
                    s.remember("project".into(), "rev", &i.to_string(), "file");
                }
                assert_eq!(s.files.len(), FILE_LIMIT);
                assert!(s.lookup(Path::new("project"), "rev", "0", 10).is_none());
                s.remember("project".into(), "rev", "large", &"x".repeat(BYTE_LIMIT));
                assert_eq!(s.files.len(), 1);
                assert_eq!(s.bytes, BYTE_LIMIT);
            });
        });
    }
}
