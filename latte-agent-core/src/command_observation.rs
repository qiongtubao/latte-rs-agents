//! Bounded, read-only worktree observations around a foreground command.
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const MAX_FILES: usize = 512;
const MAX_ENTRIES: usize = 2048;
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CHANGES: usize = 12;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    files: BTreeMap<String, Vec<u8>>,
    partial: bool,
}

impl Snapshot {
    pub(crate) fn capture(root: &Path) -> Self {
        let Ok(root) = root.canonicalize() else {
            return Self {
                files: BTreeMap::new(),
                partial: true,
            };
        };
        let start = Instant::now();
        let mut files = BTreeMap::new();
        let mut directories = vec![PathBuf::new()];
        let mut bytes_left = MAX_BYTES;
        let mut entries = 0;
        let mut partial = false;
        'scan: while let Some(dir) = directories.pop() {
            let location = root.join(&dir);
            if location.canonicalize().ok().as_ref() != Some(&location) {
                partial = true;
                continue;
            }
            let Ok(children) = std::fs::read_dir(location) else {
                partial = true;
                continue;
            };
            for entry in children {
                entries += 1;
                if entries > MAX_ENTRIES
                    || files.len() == MAX_FILES
                    || start.elapsed() >= Duration::from_millis(150)
                {
                    partial = true;
                    break 'scan;
                }
                let Ok(entry) = entry else {
                    partial = true;
                    continue;
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    partial = true;
                    continue;
                };
                if matches!(name, ".git" | ".latte" | "target" | "node_modules") {
                    continue;
                }
                let relative = dir.join(name);
                let Ok(kind) = entry.file_type() else {
                    partial = true;
                    continue;
                };
                if kind.is_dir() {
                    directories.push(relative);
                } else if kind.is_file() {
                    let result = (|| -> std::io::Result<Vec<u8>> {
                        let mut options = std::fs::OpenOptions::new();
                        options.read(true);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::OpenOptionsExt;
                            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                        }
                        let file = options.open(entry.path())?;
                        let before = file.metadata()?;
                        if !before.is_file() || before.len() > bytes_left {
                            return Err(std::io::Error::other("file outside observation limits"));
                        }
                        let mut content = Vec::new();
                        file.take(before.len() + 1).read_to_end(&mut content)?;
                        bytes_left -= (content.len() as u64).min(bytes_left);
                        if content.len() as u64 != before.len() {
                            return Err(std::io::Error::other("file changed while reading"));
                        }
                        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            hash.update(&before.permissions().mode().to_le_bytes());
                        }
                        hash.update(&content);
                        Ok(hash.finish().as_ref().to_vec())
                    })();
                    match result {
                        Ok(digest) => {
                            files.insert(relative.to_string_lossy().into_owned(), digest);
                        }
                        Err(_) => partial = true,
                    }
                } else {
                    // In particular, never follow a symlink outside the worktree.
                    partial = true;
                }
            }
        }
        Self { files, partial }
    }

    pub(crate) fn describe_changes(&self, after: &Self) -> String {
        let mut changes = Vec::new();
        for (path, hash) in &after.files {
            match self.files.get(path) {
                Some(before) if before != hash => changes.push(("修改", path)),
                None if !self.partial => changes.push(("新增", path)),
                _ => {}
            }
        }
        if !after.partial {
            changes.extend(
                self.files
                    .keys()
                    .filter(|path| !after.files.contains_key(*path))
                    .map(|path| ("删除", path)),
            );
        }
        let total = changes.len();
        let names = changes
            .into_iter()
            .take(MAX_CHANGES)
            .map(|(kind, path)| format!("{kind} {}", path.replace(char::is_control, " ")))
            .collect::<Vec<_>>()
            .join("、");
        let observed = if names.is_empty() {
            "抽查内未确认文件变化".into()
        } else {
            names
        };
        format!(
            "命令前后工作区观察（{total} 项{}）：{observed}。观察范围有限，可能包含其他并发改动，无法判断数据库、网络请求或其他目录的影响。",
            if self.partial || after.partial { "，抽查未覆盖全部文件" } else { "" },
        )
    }
}
