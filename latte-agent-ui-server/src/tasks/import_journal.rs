//! Undo information for a single import, protected by the board allocator lock.
//! The plan marker is written last. Without a plan, removing the journal commits.
use super::{resolve_project_relative, BoardMeta, PlanImportMarker, Task, TaskStore};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

const FILE: &str = ".import-undo";

#[derive(Serialize, Deserialize)]
pub(super) struct Journal {
    version: u8,
    board: BoardMeta,
    // Entries are contiguous, in the same order as create_locked.
    created: Vec<String>,
    dirty: Vec<String>,
    owners: BTreeMap<String, Option<String>>,
    outlines: BTreeMap<String, Outline>,
    marker: Option<PlanImportMarker>,
}

#[derive(Serialize, Deserialize)]
struct Outline {
    before: Option<String>,
    // Publication and child insertion may touch the same document.
    written: Vec<String>,
}

// A synced temporary file does not make its subsequent rename durable.
// Group directory flushes at transaction boundaries, while the allocator
// lock still prevents another importer from consuming these names.
pub(super) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_SYNC.with(|slot| {
        let mut path = slot.borrow_mut();
        if path.as_deref() != Some(dir) {
            return false;
        }
        path.take();
        true
    }) {
        return Err(io::Error::other("injected directory sync failure"));
    }
    #[cfg(unix)]
    fs::File::open(dir)?
        .sync_all()
        .map_err(|e| io::Error::new(e.kind(), format!("sync {}: {e}", dir.display())))?;
    // std does not expose a portable directory flush on Windows.
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(super) static FAIL_SYNC: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn sync_tree(dir: &Path, root: &Path) -> io::Result<()> {
    for parent in dir.ancestors() {
        sync_dir(parent)?;
        if parent == root {
            break;
        }
    }
    Ok(())
}

fn retire(dir: &Path) -> io::Result<()> {
    fs::remove_file(dir.join(FILE))?;
    // An unmarked import is logically committed at unlink. Returning a
    // rollback error here would undo files without a journal to protect them.
    if let Err(e) = sync_dir(dir) {
        eprintln!("[tasks] 恢复记录已删除，无法确认删除已持久化：{e}");
    }
    Ok(())
}

pub(super) fn atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn read_optional(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn filename(id: &str) -> io::Result<()> {
    if id.is_empty() || id.starts_with('.') || Path::new(id).file_name() != Some(id.as_ref()) {
        return Err(io::Error::other("导入恢复记录含非法编号"));
    }
    Ok(())
}

fn check_outline(root: &Path, rel: &str) -> io::Result<std::path::PathBuf> {
    let path = resolve_project_relative(root, rel).map_err(io::Error::other)?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("大纲路径缺少父目录"))?
        .canonicalize()?;
    let project = root.canonicalize()?;
    if !parent.starts_with(&project)
        || path.is_symlink()
        || parent.starts_with(project.join(".latte/tasks"))
    {
        return Err(io::Error::other("大纲路径超出允许的项目范围"));
    }
    Ok(path)
}

impl Journal {
    fn save(&self, dir: &Path) -> io::Result<()> {
        atomic(&dir.join(FILE), &serde_json::to_vec(self)?)?;
        sync_dir(dir)
    }

    pub(super) fn begin(
        store: &mut TaskStore,
        count: usize,
        marker: Option<&PlanImportMarker>,
    ) -> io::Result<()> {
        let mut j = Self {
            version: 1,
            board: store.meta.clone(),
            created: Vec::new(),
            dirty: Vec::new(),
            owners: BTreeMap::new(),
            outlines: BTreeMap::new(),
            marker: marker.cloned(),
        };
        let end = j.end(count)?;
        for seq in j.board.next_seq..end {
            let id = format!("{}-{seq}", j.board.id_prefix);
            filename(&id)?;
            let path = store.dir.join(format!("{id}.json"));
            if path.try_exists()? || path.is_symlink() {
                return Err(io::Error::other(format!(
                    "任务文件 {} 已存在，拒绝覆盖",
                    path.display()
                )));
            }
            if store.notion_dirty.contains_after_take(&id) {
                j.dirty.push(id.clone());
            }
            j.created.push(id);
        }
        // The initial board and its directories may have just been created.
        fs::OpenOptions::new()
            .write(true)
            .open(store.dir.join("board.json"))?
            .sync_all()?;
        sync_tree(store.dir.parent().unwrap(), store.project_root())?;
        j.save(&store.dir)?;
        store.import_journal = Some(j);
        Ok(())
    }

    fn end(&self, count: usize) -> io::Result<i64> {
        self.board
            .next_seq
            .checked_add(count as i64)
            .ok_or_else(|| io::Error::other("任务编号溢出"))
    }

    pub(super) fn outline(
        store: &mut TaskStore,
        rel: &str,
        before: Option<&str>,
        after: &str,
    ) -> io::Result<()> {
        let target = check_outline(store.project_root(), rel)?;
        // A replay must be able to resolve even a newly created outline directory.
        sync_tree(target.parent().unwrap(), store.project_root())?;
        let j = store
            .import_journal
            .as_mut()
            .ok_or_else(|| io::Error::other("缺少导入恢复记录"))?;
        for (id, previous) in &store.import_outline_owners {
            if !j.created.contains(id) && !j.owners.contains_key(id) {
                filename(id)?;
                j.owners.insert(id.clone(), previous.clone());
                if store.notion_dirty.contains_after_take(id) {
                    j.dirty.push(id.clone());
                }
            }
        }
        j.outlines
            .entry(rel.to_owned())
            .or_insert_with(|| Outline {
                before: before.map(str::to_owned),
                written: Vec::new(),
            })
            .written
            .push(after.to_owned());
        j.save(&store.dir)
    }

    fn sync_changes(&self, root: &Path, committing: bool) -> io::Result<()> {
        for rel in self.outlines.keys() {
            sync_dir(check_outline(root, rel)?.parent().unwrap())?;
        }
        let dirty = root.join(".latte/.tasks-dirty");
        if committing {
            for id in self.created.iter().chain(self.owners.keys()) {
                crate::notion_sync::sync_dirty_on_disk(root, id)?;
            }
        }
        if dirty.try_exists()? {
            sync_dir(&dirty)?;
            sync_dir(&root.join(".latte"))?;
        }
        sync_dir(&root.join(".latte/tasks"))
    }

    pub(super) fn publish(&self, store: &TaskStore) -> Result<(), String> {
        self.sync_changes(store.project_root(), true)
            .map_err(|e| format!("同步导入文件失败：{e}"))?;
        if let Some(marker) = &self.marker {
            store.mark_plan_imported(marker)?;
        }
        Ok(())
    }

    pub(super) fn finish(store: &mut TaskStore, success: bool) -> Result<(), String> {
        let Some(j) = store.import_journal.as_ref() else {
            return Ok(());
        };
        if success {
            j.publish(store)?;
        } else {
            j.sync_changes(store.project_root(), false)
                .map_err(|e| format!("同步导入回滚失败：{e}"))?;
        }
        if success && j.marker.is_some() {
            // The marker is visible. Never roll back past this point. If its
            // rename isn't confirmed durable, keep the undo file for replay.
            if let Err(e) = sync_dir(&store.imported_plans_dir()).and_then(|_| retire(&store.dir)) {
                eprintln!("[tasks] 导入标记已发布，恢复记录待清理：{e}");
            }
        } else {
            retire(&store.dir).map_err(|e| format!("删除导入恢复记录失败：{e}"))?;
        }
        store.import_journal = None;
        Ok(())
    }
}

pub(super) fn recover(root: &Path) -> io::Result<()> {
    let dir = root.join(".latte/tasks");
    let path = dir.join(FILE);
    let Some(raw) = read_optional(&path)? else {
        return Ok(());
    };
    let j: Journal = serde_json::from_str(&raw)?;
    if j.version != 1 {
        return Err(io::Error::other("未知的导入恢复记录版本"));
    }
    if let Some(marker) = &j.marker {
        filename(&marker.plan_id)?;
        let file = dir.join("imported-plans").join(&marker.plan_id);
        if let Some(raw) = read_optional(&file)? {
            let actual: PlanImportMarker = serde_json::from_str(&raw)?;
            if actual == *marker {
                sync_dir(file.parent().unwrap())?;
                return retire(&dir);
            }
            // Only a previously committed prefix may precede this session.
            if actual.plan_id != marker.plan_id
                || actual.sessions.is_empty()
                || marker.sessions.split_last().map(|(_, prev)| prev)
                    != Some(actual.sessions.as_slice())
            {
                return Err(io::Error::other("计划导入标记与恢复记录不匹配"));
            }
        }
    }

    // Validate all recovery targets before changing any file. Leave the
    // journal intact on failure so a subsequent load can safely retry.
    let board_path = dir.join("board.json");
    let board: BoardMeta = serde_json::from_slice(&fs::read(&board_path)?)?;
    if board.id_prefix != j.board.id_prefix
        || !(j.board.next_seq..=j.end(j.created.len())?).contains(&board.next_seq)
    {
        return Err(io::Error::other("看板编号与导入恢复记录不匹配"));
    }
    let mut outlines = Vec::new();
    for (rel, backup) in &j.outlines {
        let target = check_outline(root, rel)?;
        let current = read_optional(&target)?;
        if current == backup.before {
            continue;
        }
        if !current.is_some_and(|s| backup.written.contains(&s) && super::parse_outline(&s).is_ok())
        {
            return Err(io::Error::other(format!(
                "大纲 {rel} 已被外部修改，暂停导入恢复"
            )));
        }
        outlines.push((target, &backup.before));
    }
    let mut owners = Vec::new();
    for (id, previous) in &j.owners {
        filename(id)?;
        let file = dir.join(format!("{id}.json"));
        let mut task: Task = serde_json::from_slice(&fs::read(&file)?)?;
        if task.id != *id {
            return Err(io::Error::other("大纲所属任务编号不符"));
        }
        task.outline_path = previous.clone();
        owners.push((file, task));
    }
    for (offset, id) in j.created.iter().enumerate() {
        filename(id)?;
        if *id != format!("{}-{}", j.board.id_prefix, j.board.next_seq + offset as i64) {
            return Err(io::Error::other("导入恢复记录中的任务编号不连续"));
        }
        if let Some(raw) = read_optional(&dir.join(format!("{id}.json")))? {
            let task: Task = serde_json::from_str(&raw)?;
            if task.id != *id || !task.history.first().is_some_and(|h| h.actor == "import") {
                return Err(io::Error::other(format!("任务 {id} 与导入恢复记录不符")));
            }
        }
    }

    for (file, before) in outlines {
        match before {
            Some(text) => atomic(&file, text.as_bytes())?,
            None => fs::remove_file(file)?,
        }
    }
    for (file, task) in owners {
        atomic(&file, &serde_json::to_vec_pretty(&task)?)?;
    }
    for id in &j.created {
        match fs::remove_file(dir.join(format!("{id}.json"))) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            result => result?,
        }
    }
    for id in j.created.iter().chain(j.owners.keys()) {
        if !j.dirty.contains(id) {
            crate::notion_sync::clear_dirty_on_disk(root, id);
        }
    }
    atomic(&board_path, &serde_json::to_vec_pretty(&j.board)?)?;
    j.sync_changes(root, false)?;
    retire(&dir)
}
