//! Durable undo log for an explicit whole-book export. The publication lock
//! excludes writers from backup creation through installation or recovery.
use super::*;
use std::fs;

#[derive(Serialize, Deserialize)]
struct Undo {
    format: String,
    files: Vec<(String, Option<String>, String)>,
}

fn location(cwd: &Path, id: &str) -> std::path::PathBuf {
    cwd.join(format!(".latte/code2book/{id}/export-rollback"))
}

fn prepare(cwd: &Path, id: &str, format: &str, staged: &Staged) -> Result<(), String> {
    let dir = location(cwd, id);
    let backup = tempfile::tempdir_in(dir.parent().unwrap()).map_err(|e| e.to_string())?;
    let mut undo = Undo {
        format: format.to_owned(),
        files: Vec::new(),
    };
    for (i, (path, staged_file)) in staged.iter().enumerate() {
        let target = output_target(cwd, path)?;
        let prior = match target.symlink_metadata() {
            Ok(meta) if meta.is_file() => {
                let bytes = fs::read(&target).map_err(|e| format!("备份 {path}：{e}"))?;
                let dest = backup.path().join(i.to_string());
                fs::write(&dest, &bytes).map_err(|e| e.to_string())?;
                fs::set_permissions(dest, meta.permissions()).map_err(|e| e.to_string())?;
                Some(sha256(&bytes))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            _ => return Err(format!("导出目标不是普通文件：{path}")),
        };
        let incoming = sha256(&fs::read(staged_file).map_err(|e| e.to_string())?);
        undo.files.push((path.clone(), prior, incoming));
    }
    atomic_write(backup.path(), "undo.json", &encode(&undo)?)?;
    fs::rename(backup.path(), dir).map_err(|e| format!("保存导出回滚记录失败：{e}"))
}

// Retire the entire log in one rename. A crash during cleanup must never
// expose an incomplete set of backups as an active transaction.
fn retire(dir: &Path) -> Result<(), String> {
    let trash = tempfile::tempdir_in(dir.parent().unwrap()).map_err(|e| e.to_string())?;
    fs::rename(dir, trash.path().join("done")).map_err(|e| format!("清理导出回滚记录失败：{e}"))
}

pub(super) fn recover(cwd: &Path, id: &str) -> Result<(), String> {
    let dir = location(cwd, id);
    match dir.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Ok(m) if m.is_dir() => (),
        _ => return Err("导出回滚目录异常".into()),
    }
    let raw = fs::read(dir.join("undo.json")).map_err(|e| format!("读取回滚记录失败：{e}"))?;
    let undo: Undo = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let name = &undo.format;
    if !matches!(name.as_str(), "md" | "html" | "both") {
        return Err("无效回滚格式".into());
    }
    let mut restored = Vec::new();
    let mut created = Vec::new();
    for (i, (path, prior, incoming)) in undo.files.iter().enumerate() {
        if !(path.starts_with(&format!("docs/books/{id}/")) || path == &page_manifest(id))
            || !safe_path(path)
        {
            return Err("导出回滚路径越界".into());
        }
        let target = output_target(cwd, path)?;
        let current = match target.symlink_metadata() {
            Ok(meta) if meta.is_file() => {
                Some(sha256(&fs::read(&target).map_err(|e| e.to_string())?))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            _ => return Err(format!("回滚目标不是普通文件：{path}")),
        };
        if &current == prior {
            continue;
        }
        if current.as_ref() != Some(incoming) {
            return Err(format!("文件在导出后被修改，保留原文件和备份：{path}"));
        }
        if let Some(hash) = prior {
            let backup = dir.join(i.to_string());
            let meta = backup.symlink_metadata().map_err(|e| e.to_string())?;
            if !meta.is_file() {
                return Err("备份文件类型异常".into());
            }
            let bytes = fs::read(backup).map_err(|e| e.to_string())?;
            if sha256(&bytes) != *hash {
                return Err(format!("备份损坏：{path}"));
            }
            let file = stage_bytes(cwd, path, &bytes)?;
            fs::set_permissions(&file, meta.permissions()).map_err(|e| e.to_string())?;
            restored.push((path.clone(), file));
        } else {
            created.push(target);
        }
    }
    install(cwd, restored)?;
    for target in created {
        if let Err(e) = fs::remove_file(&target) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("撤销新增文件 {}：{e}", target.display()));
            }
        }
    }
    let status = format!(".latte/code2book/{id}/exports/{name}.json");
    let failed = json!({"schema_version":SCHEMA,"book":id,"format":name,"status":"failed","error":"导出中断，已恢复原文件","retry":format!("/book-export {id} {name}")});
    atomic_write(cwd, &status, &encode(&failed)?)?;
    retire(&dir)
}

pub(super) fn publish(
    cwd: &Path,
    id: &str,
    name: &str,
    staged: Staged,
    completed: &str,
) -> Result<(), String> {
    prepare(cwd, id, name, &staged)?;
    install_prepared(cwd, id, name, staged, completed)
}

fn install_prepared(
    cwd: &Path,
    id: &str,
    name: &str,
    staged: Staged,
    completed: &str,
) -> Result<(), String> {
    let result = install(cwd, staged)
        .and_then(|_| {
            atomic_write(
                cwd,
                &format!(".latte/code2book/{id}/exports/{name}.json"),
                completed,
            )
        })
        .and_then(|_| retire(&location(cwd, id)));
    if let Err(e) = result {
        return Err(match recover(cwd, id) {
            Ok(()) => format!("{e}；已恢复原文件"),
            Err(reason) => format!("{e}；回滚尚未完成，已保留备份：{reason}"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failure_after_first_replacement_and_interrupted_export_restore_the_previous_edition() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let _guard = lock(cwd, "test").unwrap();
        let old = "docs/books/test/README.md";
        let new = "docs/books/test/index.html";
        atomic_write(cwd, old, "old").unwrap();
        let manifest = page_manifest("test");
        atomic_write(cwd, &manifest, "old map").unwrap();
        let pages = || {
            stage_all(
                cwd,
                vec![
                    (old.into(), "new".into()),
                    (new.into(), "added".into()),
                    (manifest.clone(), "new map".into()),
                ],
            )
            .unwrap()
        };
        let staged = pages();
        prepare(cwd, "test", "both", &staged).unwrap();
        fs::remove_file(&staged[1].1).unwrap();
        let e = install_prepared(cwd, "test", "both", staged, "{}").unwrap_err();
        assert!(e.contains("已恢复原文件"), "{e}");
        assert_eq!(fs::read_to_string(cwd.join(old)).unwrap(), "old");
        let staged = pages();
        prepare(cwd, "test", "both", &staged).unwrap();
        install(cwd, staged).unwrap();
        atomic_write(cwd, old, "user edit").unwrap();
        assert!(recover(cwd, "test").unwrap_err().contains("被修改"));
        assert_eq!(fs::read_to_string(cwd.join(old)).unwrap(), "user edit");
        atomic_write(cwd, old, "new").unwrap();
        drop(_guard);
        let _guard = lock(cwd, "test").unwrap();
        assert_eq!(fs::read_to_string(cwd.join(old)).unwrap(), "old");
        assert_eq!(fs::read_to_string(cwd.join(manifest)).unwrap(), "old map");
        assert!(!cwd.join(new).exists() && !location(cwd, "test").exists());
    }
}
