//! Local book state is authoritative. Backends may retain old graph events.
use super::*;

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryPolicy {
    pub default: Option<bool>,
    #[serde(default)]
    pub workflows: BTreeMap<String, bool>,
}

// Keep permission to send summaries out of source-controlled project files.
fn location(root: &Path) -> Result<(std::path::PathBuf, String), String> {
    let home = crate::global_config::GlobalConfig::global_dir().ok_or("未配置用户目录")?;
    let path = root.canonicalize().map_err(|e| e.to_string())?;
    let id = publication::sha256(path.to_str().ok_or("项目路径不是 UTF-8")?.as_bytes());
    Ok((home, format!("book-memory/{id}.json")))
}

fn policy(root: &Path) -> Result<MemoryPolicy, String> {
    let (home, path) = location(root)?;
    Ok(board_context::read(&home, &path)?.unwrap_or_default())
}

fn default_enabled() -> bool {
    std::env::var("LATTE_BOOK_MEMORY_AUTO").as_deref() == Ok("1")
}

pub(super) fn enabled(root: &Path, workflow: &str, flag: Option<bool>) -> bool {
    if flag == Some(false) {
        return false;
    }
    let Ok(p) = policy(root) else { return false };
    p.workflows
        .get(workflow)
        .copied()
        .or(flag)
        .or(p.default)
        .unwrap_or_else(default_enabled)
}

pub fn memory_policy(cwd: &Path, change: Option<MemoryPolicy>) -> Result<Value, String> {
    let root = crate::task_worktree::TaskWorktree::resolve_repo_root(cwd)
        .unwrap_or_else(|_| cwd.to_owned());
    if let Some(p) = change {
        if p.workflows.keys().any(|k| {
            !matches!(
                k.as_str(),
                "book_outline" | "code2book_write_article" | "manual_publish" | "semantic_bridge"
            )
        }) {
            return Err("不支持的书稿工作流".into());
        }
        let (home, path) = location(&root)?;
        atomic_write(&home, &path, &encode(&p)?)?;
    }
    let p = policy(&root)?;
    let configured = matches!(
        crate::project_memory::ProjectMemory::discover(cwd),
        Ok(Some(_))
    );
    Ok(json!({"policy":p,"environment":default_enabled(),"configured":configured}))
}

pub(super) type Queue = BTreeMap<String, BTreeSet<String>>;
fn queue_path(id: &str) -> String {
    format!(".latte/code2book/{id}/rechecks.json")
}
pub(super) fn queue(cwd: &Path, id: &str) -> Result<Queue, String> {
    Ok(board_context::read(cwd, &queue_path(id))?.unwrap_or_default())
}

// Reading prerequisites can differ from hard writing dependencies. Include
// optional frozen recaps and callbacks even when not adjacent in the book.
fn references(a: &Article, receipt: &Value) -> BTreeSet<String> {
    let mut keys: BTreeSet<_> = a
        .after
        .iter()
        .chain(a.writing_dependencies())
        .cloned()
        .collect();
    if let Some(r) = &a.reader {
        if r.from != "base" {
            keys.insert(r.from.clone());
        }
    }
    let blocks = &receipt["_blocks"];
    if let Some(deps) = blocks["dependencies"].as_object() {
        keys.extend(deps.keys().cloned())
    }
    if let Some(items) = blocks["callbacks"]["incoming"].as_array() {
        keys.extend(
            items
                .iter()
                .filter_map(|v| v["origin"].as_str().map(str::to_owned)),
        );
    }
    if let Some(memory) = blocks["memory_sources"].as_array() {
        keys.extend(memory.iter().filter_map(|k| k.as_str().map(str::to_owned)));
    }
    keys
}

pub(super) fn scoped(
    cwd: &Path,
    id: &str,
    book: &Book,
    changed: &str,
    exempt: &BTreeSet<String>,
    echoes: &BTreeSet<String>,
) -> Result<Queue, String> {
    let mut reached = BTreeSet::from([changed.to_owned()]);
    let mut result = Queue::new();
    for ch in chapters(book) {
        for a in &ch.articles {
            if a.key == changed {
                continue;
            }
            let raw = board_context::read::<Value>(cwd, &published_draft(id, &ch.key, &a.key))?;
            let mut causes: BTreeSet<_> = references(a, raw.as_ref().unwrap_or(&Value::Null))
                .intersection(&reached)
                .cloned()
                .collect();
            if echoes.contains(&a.key) {
                causes.insert(changed.to_owned());
            }
            if exempt.contains(&a.key) {
                causes.remove(changed);
            }
            if !causes.is_empty() {
                reached.insert(a.key.clone());
                if raw.is_some() {
                    result.insert(a.key.clone(), causes);
                }
            }
        }
    }
    Ok(result)
}

// Stage before the receipt so recovery after a partial install is idempotent.
pub(super) fn stage_queue(
    cwd: &Path,
    id: &str,
    book: &Book,
    ch: &str,
    key: &str,
    next: &str,
    restoring: bool,
) -> Result<Option<(String, String)>, String> {
    let Some(old) = publication::read_regular(cwd, &published_draft(id, ch, key))? else {
        return Ok(None);
    };
    if old == next.as_bytes() {
        return Ok(None);
    }
    let receipt: Value = serde_json::from_str(next).map_err(|e| e.to_string())?;
    let scope = &receipt["_blocks"]["knowledge"];
    let selective = !restoring
        && scope["base"] == publication::sha256(&old)
        && publication::verified_blocks(&receipt)?;
    if !restoring
        && !selective
        && publication::dependency_version(&old) == publication::dependency_version(next.as_bytes())
    {
        return Ok(None);
    }
    let mut pending = queue(cwd, id)?;
    pending.remove(key);
    let exempt = if selective {
        serde_json::from_value(scope["exempt"].clone()).unwrap_or_default()
    } else {
        BTreeSet::new()
    };
    let echoes = if restoring {
        BTreeSet::new()
    } else {
        serde_json::from_value(receipt["_blocks"]["echoes"].clone()).unwrap_or_default()
    };
    for (article, reasons) in scoped(cwd, id, book, key, &exempt, &echoes)? {
        pending.entry(article).or_default().extend(reasons);
    }
    Ok(Some((queue_path(id), encode(&pending)?)))
}

pub(super) fn require_ready(cwd: &Path, id: &str, book: &Book, key: &str) -> Result<(), String> {
    let pending = queue(cwd, id)?;
    if pending.is_empty() {
        return Ok(());
    }
    let a = outline_articles(&book.outline)
        .find(|a| a.key == key)
        .ok_or("篇目不存在")?;
    let chapter = chapters(book)
        .find(|c| c.articles.iter().any(|a| a.key == key))
        .ok_or("章节不存在")?;
    let prior = board_context::read::<Value>(cwd, &published_draft(id, &chapter.key, key))?
        .unwrap_or(Value::Null);
    let mut upstream = references(a, &prior);
    if let Some(extra) = pending.get(key) {
        upstream.extend(extra.iter().cloned())
    }
    if let Some(prior) = upstream.iter().find(|k| pending.contains_key(*k)) {
        return Err(format!("上游 {prior} 仍待复审，请先审阅上游文章"));
    }
    Ok(())
}

// Bind reviews to the actual editions which triggered the recheck, including
// reading-only links that would not change the usual writing-input digest.
pub(super) fn recheck_inputs(
    cwd: &Path,
    id: &str,
    book: &Book,
    key: &str,
) -> Result<Option<Value>, String> {
    let pending = queue(cwd, id)?;
    let Some(causes) = pending.get(key) else {
        return Ok(None);
    };
    let mut inputs = BTreeMap::new();
    for ch in chapters(book) {
        for a in &ch.articles {
            if !causes.contains(&a.key) {
                continue;
            }
            let Some(raw) = publication::read_regular(cwd, &published_draft(id, &ch.key, &a.key))?
            else {
                continue;
            };
            let receipt: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            if !publication::verified_blocks(&receipt)? {
                return Err(format!("上游 {} 验收记录无效", a.key));
            }
            inputs.insert(
                &a.key,
                json!({"version":publication::sha256(&raw),"recap":receipt["recap"],
                    "points":receipt["_blocks"]["knowledge"]["points"].as_object().map(|m|m.iter().filter_map(|(name,p)|{
                        let link=&p["links"][key];
                        (!link.is_null()).then(||json!({"name":name,"claim":p["claim"],"link":link}))
                    }).collect::<Vec<_>>())}),
            );
        }
    }
    Ok(Some(json!(inputs)))
}
