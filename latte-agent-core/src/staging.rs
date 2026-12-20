//! Workflow 文档暂存层（staging overlay）。
//!
//! 问题：长 workflow（如 design_and_plan）的中途步骤会把未终审的文档
//! 直接写进仓库最终位置——workflow 失败/内容有误时残留污染后续会话，
//! 下游角色还会把未核验的草稿当权威引用（信息偏差）。
//!
//! 方案：workflow toml 声明 `staging = true` 后，本次 run 内所有角色
//! 的 `write` 被重定向到 `<cwd>/.latte/staging/<wf_id>/`（按项目相对
//! 路径镜像），`read` 优先读暂存副本（overlay，下游能看到本 run 最新
//! 草稿而不是旧文件或空气）。workflow 整体 ok 时由发布日志
//! 把文件移到目标位置；失败/取消则保留暂存目录供人工检查，一行
//! `rm -rf` 可清理。
//!
//! `bash` 是**感知**而非拦截（见 [`Staging::wrap_tools`] 的 bash 分支）：
//! 无法可靠改写任意 shell 命令里的路径（`git log docs/a.md` 改成暂存路径
//! 就直接坏了），所以改为让它知情——注入 `LATTE_STAGING_ROOT` 环境变量，
//! 并在命令触碰到「有暂存草稿的路径」时在返回值里挂 `stagingNotice`，
//! 点名哪些文件的权威版本在暂存区。否则会出现很具体的错读：`read` 看到
//! 的是本 run 的草稿，`bash cat` 同一路径看到的却是仓库里的旧版本，
//! 两个通道对同一个文件给出不同答案，而模型无从察觉。
//!
//! 已知边界：`edit` / `doc_write` / `spawn` 等其它写通道仍不拦截；
//! 目录 listing 不合并暂存项。

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use latte_rs_agent_tools::error::ToolError;
use latte_rs_agent_tools::types::{SharedToolHandler, Tool, ToolManager};
use serde::{Deserialize, Serialize};

/// Acknowledged draft writes become eligible for a publication plan only
/// after the workflow accepts its final output.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestEntry {
    /// 归一化后的绝对目标路径（promote 的目的地）。
    dest_abs: String,
    /// 暂存文件绝对路径。
    staged: String,
    role: String,
    digest: Vec<u8>,
    base: DraftBase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DraftBase {
    resolved_destination: PathBuf,
    digest: Option<Vec<u8>>,
}

impl DraftBase {
    fn capture(destination: &Path) -> io::Result<Self> {
        Ok(Self {
            resolved_destination: resolved_destination(destination)?,
            digest: file_digest(destination)?,
        })
    }

    fn verify(&self, destination: &Path) -> io::Result<()> {
        if self.resolved_destination != resolved_destination(destination)?
            || self.digest != file_digest(destination)?
        {
            return Err(io::Error::other(format!(
                "草稿对应的工作区目标已变化：{}",
                destination.display()
            )));
        }
        Ok(())
    }
}

pub struct Staging {
    /// `<cwd>/.latte/staging/<wf_id>`。
    root: PathBuf,
    cwd: PathBuf,
    workflow_id: String,
    entries: parking_lot::Mutex<Vec<ManifestEntry>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PublishEntry {
    destination: PathBuf,
    resolved_destination: PathBuf,
    draft: PathBuf,
    digest: Vec<u8>,
    previous_digest: Option<Vec<u8>>,
    published: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Publication {
    entries: Vec<PublishEntry>,
    pub summary: String,
    pub keyed_outputs: std::collections::HashMap<String, String>,
    completed: bool,
}

fn file_digest(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(io::Error::other(format!("{} 不是普通文件", path.display())));
    }
    let mut file = File::open(path)?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0; 8192];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(Some(digest.finish().as_ref().to_vec()));
        }
        digest.update(&buffer[..read]);
    }
}

fn resolved_destination(path: &Path) -> io::Result<PathBuf> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("目标缺少父目录"))?;
    let mut existing = parent;
    let ancestor = loop {
        match existing.canonicalize() {
            Ok(ancestor) => break ancestor,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                existing = existing.parent().ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    };
    Ok(ancestor.join(path.strip_prefix(existing).map_err(io::Error::other)?))
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn sync_draft_parents(draft: &Path, cwd: &Path) -> io::Result<()> {
    for path in draft
        .ancestors()
        .skip(1)
        .take_while(|path| path.starts_with(cwd))
    {
        sync_directory(path)?;
    }
    Ok(())
}

fn save_staging_record(path: &Path, record: &impl Serialize) -> io::Result<()> {
    let parent = path.parent().expect("staging record directory");
    std::fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut temp, record)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    sync_directory(parent)
}

// A concurrent fork can keep the open file description alive after close.
// Release the lock at the end of publish, including on early returns.
struct PublicationLock(File);

impl Drop for PublicationLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Publication {
    fn path(cwd: &Path, wf_id: &str) -> PathBuf {
        cwd.join(".latte/workflow-runs")
            .join(format!("{wf_id}.publication.json"))
    }

    pub(crate) fn load(cwd: &Path, wf_id: &str) -> io::Result<Option<Self>> {
        match std::fs::read(Self::path(cwd, wf_id)) {
            Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    // The intent survives cleanup so a restart after the last rename can
    // return the accepted result without starting the workflow engine again.
    pub(crate) fn publish(&mut self, cwd: &Path, wf_id: &str) -> io::Result<usize> {
        let root = cwd.join(".latte/staging").join(wf_id);
        let plan_path = Self::path(cwd, wf_id);
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(plan_path.with_extension("lock"))?;
        lock.try_lock()
            .map_err(|error| io::Error::other(format!("发布正在收尾或无法加锁：{error}")))?;
        let _guard = PublicationLock(lock);
        // Another process may have advanced the plan between load and lock.
        *self = Self::load(cwd, wf_id)?.ok_or_else(|| io::Error::other("找不到发布计划"))?;
        if self.completed {
            return Ok(self.entries.len());
        }
        for index in 0..self.entries.len() {
            let entry = &self.entries[index];
            if !entry.draft.starts_with(&root)
                || !entry.destination.is_absolute()
                || entry.destination.starts_with(&root)
                || [&entry.destination, &entry.draft].iter().any(|path| {
                    path.components()
                        .any(|component| component == Component::ParentDir)
                })
            {
                return Err(io::Error::other("暂存发布路径无效"));
            }
            if resolved_destination(&entry.destination)? != entry.resolved_destination {
                return Err(io::Error::other(format!(
                    "{} 的父目录指向已变化",
                    entry.destination.display()
                )));
            }
            let found = file_digest(&entry.destination)?;
            if found.as_ref() == Some(&entry.digest) {
                if !entry.published {
                    if let Some(parent) = entry.destination.parent() {
                        sync_directory(parent)?;
                    }
                    self.entries[index].published = true;
                    save_staging_record(&plan_path, self)?;
                }
                continue;
            }
            if entry.published
                || found != entry.previous_digest
                || !entry
                    .draft
                    .canonicalize()?
                    .starts_with(root.canonicalize()?)
                || file_digest(&entry.draft)?.as_ref() != Some(&entry.digest)
            {
                return Err(io::Error::other(format!(
                    "{} 的目标文件或草稿已变化",
                    entry.destination.display()
                )));
            }
            let parent = entry
                .destination
                .parent()
                .ok_or_else(|| io::Error::other("目标缺少父目录"))?;
            std::fs::create_dir_all(parent)?;
            let mut temp = tempfile::NamedTempFile::new_in(parent)?;
            let mut draft = File::open(&entry.draft)?;
            std::io::copy(&mut draft, &mut temp)?;
            temp.as_file()
                .set_permissions(draft.metadata()?.permissions())?;
            temp.as_file().sync_all()?;
            if file_digest(temp.path())?.as_ref() != Some(&entry.digest)
                || resolved_destination(&entry.destination)? != entry.resolved_destination
                || file_digest(&entry.destination)? != entry.previous_digest
            {
                return Err(io::Error::other(format!(
                    "{} 在发布时已变化",
                    entry.destination.display()
                )));
            }
            temp.persist(&entry.destination)?;
            sync_directory(parent)?;
            self.entries[index].published = true;
            save_staging_record(&plan_path, self)?;
        }
        self.completed = true;
        save_staging_record(&plan_path, self)?;
        if let Err(error) = std::fs::remove_dir_all(&root) {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(%wf_id, %error, "could not remove published staging drafts");
            }
        }
        let _ = std::fs::remove_file(Staging::manifest_path(cwd, wf_id));
        Ok(self.entries.len())
    }
}

impl Staging {
    pub fn new(cwd: &Path, wf_id: &str) -> Arc<Self> {
        let root = cwd.join(".latte").join("staging").join(wf_id);
        let _ = std::fs::create_dir_all(&root);
        Arc::new(Self {
            root,
            cwd: cwd.to_path_buf(),
            workflow_id: wf_id.into(),
            entries: parking_lot::Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn has_unapproved_drafts(cwd: &Path, wf_id: &str) -> io::Result<bool> {
        if Self::manifest_path(cwd, wf_id).try_exists()? {
            return Ok(true);
        }
        match std::fs::read_dir(cwd.join(".latte/staging").join(wf_id)) {
            Ok(mut entries) => entries.next().transpose().map(|entry| entry.is_some()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn remove_publication(cwd: &Path, wf_id: &str) {
        let _ = std::fs::remove_file(Publication::path(cwd, wf_id));
        let _ = std::fs::remove_file(Self::manifest_path(cwd, wf_id));
    }

    fn manifest_path(cwd: &Path, wf_id: &str) -> PathBuf {
        cwd.join(".latte/workflow-runs")
            .join(format!("{wf_id}.drafts.json"))
    }

    /// Only drafts explicitly confirmed by the writer are eligible for carry.
    pub(crate) fn load_drafts(cwd: &Path, wf_id: &str) -> io::Result<Arc<Self>> {
        let root = cwd.join(".latte/staging").join(wf_id);
        let entries: Vec<ManifestEntry> =
            serde_json::from_slice(&std::fs::read(Self::manifest_path(cwd, wf_id))?)?;
        if entries.is_empty() {
            return Err(io::Error::other("暂存草稿缺少写入清单"));
        }
        let staging = Arc::new(Self {
            root,
            cwd: cwd.to_owned(),
            workflow_id: wf_id.into(),
            entries: parking_lot::Mutex::new(entries),
        });
        let receipts = crate::tool_effects::checkpointed_staged_digests(cwd, wf_id)?;
        let root = staging.root.canonicalize()?;
        for entry in staging.entries.lock().iter() {
            let destination = Path::new(&entry.dest_abs);
            let draft = Path::new(&entry.staged);
            if !destination.is_absolute()
                || destination
                    .components()
                    .any(|part| part == Component::ParentDir)
                || draft != staging.staged_path(destination)
                || !draft.canonicalize()?.starts_with(&root)
                || file_digest(draft)?.as_ref() != Some(&entry.digest)
            {
                return Err(io::Error::other(format!(
                    "暂存草稿缺失或已变化：{}",
                    draft.display()
                )));
            }
            let relative = destination.strip_prefix(cwd).map_err(io::Error::other)?;
            let digest: String = entry
                .digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            if !receipts.contains(&(relative.to_owned(), digest)) {
                return Err(io::Error::other("暂存草稿没有进入检查点的写入回执"));
            }
            entry.base.verify(destination)?;
        }
        Ok(staging)
    }

    pub(crate) fn carry_drafts(&self, wf_id: &str) -> io::Result<Arc<Self>> {
        let next = Self::new(&self.cwd, wf_id);
        let mut entries = Vec::new();
        for entry in self.entries.lock().iter() {
            let draft = next.staged_path(Path::new(&entry.dest_abs));
            let parent = draft
                .parent()
                .ok_or_else(|| io::Error::other("草稿缺少父目录"))?;
            std::fs::create_dir_all(parent)?;
            let mut temp = tempfile::NamedTempFile::new_in(parent)?;
            let mut source = File::open(&entry.staged)?;
            std::io::copy(&mut source, &mut temp)?;
            temp.as_file()
                .set_permissions(source.metadata()?.permissions())?;
            temp.as_file().sync_all()?;
            if file_digest(temp.path())?.as_ref() != Some(&entry.digest) {
                return Err(io::Error::other("暂存草稿在复制期间已变化"));
            }
            temp.persist_noclobber(&draft)?;
            sync_draft_parents(&draft, &self.cwd)?;
            entries.push(ManifestEntry {
                staged: draft.to_string_lossy().into_owned(),
                ..entry.clone()
            });
        }
        save_staging_record(&Self::manifest_path(&next.cwd, wf_id), &entries)?;
        *next.entries.lock() = entries;
        Ok(next)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 相对路径按 cwd 归一化为绝对路径。
    fn resolve(&self, path: &str) -> PathBuf {
        let p = PathBuf::from(path);
        if p.is_absolute() {
            p
        } else {
            self.cwd.join(p)
        }
    }

    /// 目标绝对路径 → 暂存镜像路径。项目内按相对路径镜像；项目外
    /// 路径镜像到 `_ext/` 下（剥掉根组件，避免写出暂存区）。
    fn staged_path(&self, dest_abs: &Path) -> PathBuf {
        if let Ok(rel) = dest_abs.strip_prefix(&self.cwd) {
            return self.root.join(rel);
        }
        let mut p = self.root.join("_ext");
        for c in dest_abs.components() {
            if let Component::Normal(s) = c {
                p.push(s);
            }
        }
        p
    }

    /// 把 tool manager 里的 write/read 换成暂存包装版（不存在则跳过）。
    /// 包装策略：重写 path 到暂存区后**调用原 handler**——fs 语义
    /// （createDirs/overwrite/行选择器）零重复，返回 json 里把 path
    /// 改回模型请求的原路径并附 `stagedAs`，模型可感知但不困惑。
    pub fn wrap_tools(self: &Arc<Self>, tm: &Arc<dyn ToolManager>, role_id: &str) {
        if let Some(orig) = tm.get_tool("write") {
            let st = Arc::clone(self);
            let orig_handler = orig.handler.clone();
            let role = role_id.to_string();
            let handler: SharedToolHandler = Arc::new(move |input, ctx| {
                let st = Arc::clone(&st);
                let orig_handler = orig_handler.clone();
                let role = role.clone();
                Box::pin(async move {
                    let path = input
                        .get("path")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| ToolError::other("path is required"))?;
                    let dest_abs = st.resolve(path);
                    if dest_abs
                        .components()
                        .any(|part| part == Component::ParentDir)
                    {
                        return Err(ToolError::other("暂存写入路径不能包含 .."));
                    }
                    let staged = st.staged_path(&dest_abs);
                    let prior_base = st
                        .entries
                        .lock()
                        .iter()
                        .find(|entry| Path::new(&entry.dest_abs) == dest_abs)
                        .map(|entry| entry.base.clone());
                    let base = match prior_base {
                        Some(base) => base,
                        None => {
                            let destination = dest_abs.clone();
                            tokio::task::spawn_blocking(move || DraftBase::capture(&destination))
                                .await
                                .map_err(|error| {
                                    ToolError::execution_str("write", error.to_string())
                                })?
                                .map_err(|error| {
                                    ToolError::execution_str("write", error.to_string())
                                })?
                        }
                    };
                    let mut rewritten = input.clone();
                    rewritten["path"] = serde_json::json!(staged.to_string_lossy());
                    let mut out = (orig_handler)(rewritten, ctx).await?;
                    let content = input
                        .get("content")
                        .and_then(|value| value.as_str())
                        .ok_or_else(|| ToolError::other("content is required"))?;
                    if out["success"] != true {
                        return Ok(out);
                    }
                    let staged_to_sync = staged.clone();
                    let cwd = st.cwd.clone();
                    tokio::task::spawn_blocking(move || {
                        OpenOptions::new()
                            .write(true)
                            .open(&staged_to_sync)?
                            .sync_all()?;
                        sync_draft_parents(&staged_to_sync, &cwd)
                    })
                    .await
                    .map_err(|error| ToolError::execution_str("write", error.to_string()))?
                    .map_err(|error| ToolError::execution_str("write", error.to_string()))?;
                    let entry = ManifestEntry {
                        dest_abs: dest_abs.to_string_lossy().into_owned(),
                        staged: staged.to_string_lossy().into_owned(),
                        role,
                        digest: ring::digest::digest(&ring::digest::SHA256, content.as_bytes())
                            .as_ref()
                            .to_vec(),
                        base,
                    };
                    let mut entries = st.entries.lock();
                    let mut updated = entries.clone();
                    updated.retain(|prior| prior.dest_abs != entry.dest_abs);
                    updated.push(entry);
                    save_staging_record(&Self::manifest_path(&st.cwd, &st.workflow_id), &updated)
                        .map_err(|error| ToolError::execution_str("write", error.to_string()))?;
                    *entries = updated;
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("path".into(), serde_json::json!(path));
                        obj.insert(
                            "stagedAs".into(),
                            serde_json::json!(staged.to_string_lossy()),
                        );
                    }
                    Ok(out)
                })
            });
            let wrapped = Tool::builder(
                "write",
                format!(
                    "{}（workflow 暂存模式：先写草稿区，workflow 终审通过后自动落到目标路径）",
                    orig.description
                ),
                orig.input_schema.clone(),
                handler,
            )
            .concurrency_safe(orig.concurrency_safe)
            .build();
            tm.unregister("write");
            tm.register(wrapped, None);
        }

        if let Some(orig) = tm.get_tool("read") {
            let st = Arc::clone(self);
            let orig_handler = orig.handler.clone();
            let handler: SharedToolHandler = Arc::new(move |input, ctx| {
                let st = Arc::clone(&st);
                let orig_handler = orig_handler.clone();
                Box::pin(async move {
                    // `paths` 批量：逐项做 overlay 改写后交给内层（批量适配器）
                    // 一次执行，再把每个 file 的 path 还原成调用方给的原值。
                    //
                    // 必须在这里处理：`wrap_tools` 是**外层**包装（拿已注册的
                    // read 再包一次），批量适配器在内层。原来这里直接
                    // `input["path"].ok_or("path is required")`，于是
                    // staging 启用时（`design_and_plan.toml`）任何 `paths`
                    // 调用都在到达批量适配器之前就报错。
                    if let Some(items) = input.get("paths").and_then(|v| v.as_array()) {
                        let mut rewritten_items = Vec::with_capacity(items.len());
                        // 原始入参 → 命中暂存区时的 staged 绝对路径。
                        let mut staged_of: Vec<(String, Option<String>)> =
                            Vec::with_capacity(items.len());
                        for item in items {
                            let Some(spec) = item.as_str() else {
                                // 非字符串项交给内层报错，形状与非 staging 路径一致。
                                return (orig_handler)(input, ctx).await;
                            };
                            let (file_part, selector) = split_path_selector(spec);
                            let dest_abs = st.resolve(file_part);
                            let staged = st.staged_path(&dest_abs);
                            if staged.is_file() {
                                let staged_str = staged.to_string_lossy().into_owned();
                                let rewritten_spec = match selector {
                                    Some(sel) => format!("{staged_str}:{sel}"),
                                    None => staged_str.clone(),
                                };
                                rewritten_items.push(serde_json::Value::String(rewritten_spec));
                                staged_of.push((spec.to_string(), Some(staged_str)));
                            } else {
                                // 暂存未命中：原样走真实 fs。
                                rewritten_items.push(item.clone());
                                staged_of.push((spec.to_string(), None));
                            }
                        }
                        let mut rewritten = input.clone();
                        rewritten["paths"] = serde_json::Value::Array(rewritten_items);
                        let mut out = (orig_handler)(rewritten, ctx).await?;
                        // 还原 path 并标注 stagedFrom。`files` 与输入同序
                        // （批量适配器用 `buffered` 保序）；失败项落在 `failed`
                        // 里，所以按 files 实际长度对齐前缀即可。
                        if let Some(files) = out.get_mut("files").and_then(|v| v.as_array_mut()) {
                            for (file, (orig_spec, staged)) in
                                files.iter_mut().zip(staged_of.iter())
                            {
                                let Some(obj) = file.as_object_mut() else {
                                    continue;
                                };
                                obj.insert("path".into(), serde_json::json!(orig_spec));
                                if let Some(staged) = staged {
                                    obj.insert("stagedFrom".into(), serde_json::json!(staged));
                                }
                            }
                        }
                        return Ok(out);
                    }

                    let path = input
                        .get("path")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| ToolError::other("path is required"))?;
                    let (file_part, selector) = split_path_selector(path);
                    let dest_abs = st.resolve(file_part);
                    let staged = st.staged_path(&dest_abs);
                    if !staged.is_file() {
                        // 暂存未命中：原样走真实 fs（目录 listing 同理不合并）。
                        return (orig_handler)(input, ctx).await;
                    }
                    let staged_str = staged.to_string_lossy().into_owned();
                    let rewritten_path = match selector {
                        Some(sel) => format!("{staged_str}:{sel}"),
                        None => staged_str,
                    };
                    let mut rewritten = input.clone();
                    rewritten["path"] = serde_json::json!(rewritten_path);
                    let mut out = (orig_handler)(rewritten, ctx).await?;
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("path".into(), serde_json::json!(path));
                        obj.insert(
                            "stagedFrom".into(),
                            serde_json::json!(staged.to_string_lossy()),
                        );
                    }
                    Ok(out)
                })
            });
            let wrapped = Tool::builder(
                "read",
                orig.description.clone(),
                orig.input_schema.clone(),
                handler,
            )
            .concurrency_safe(orig.concurrency_safe)
            .build();
            tm.unregister("read");
            tm.register(wrapped, None);
        }

        // ── bash：感知，不拦截 ────────────────────────────────────
        // 为什么不改写命令：bash 收的是任意 shell 字符串，把里面的路径
        // 替换成暂存路径会坏掉一大类命令（`git log docs/a.md`、
        // `cargo test`、相对路径拼接…）。所以给它三件事：
        //   1. `LATTE_STAGING_ROOT` / `LATTE_STAGING_ACTIVE` 环境变量
        //      —— 需要读写草稿的命令可以直接寻址；
        //   2. 描述里写清规则，模型知道 bash 写出去的东西**不会**进
        //      暂存区、也不会被 promote；
        //   3. 命令触碰到有草稿的路径时，返回值挂 `stagingNotice`
        //      点名它读到的可能是旧版本 —— 这是最容易踩的坑：`read`
        //      给草稿、`bash cat` 给旧文件，同一路径两个答案。
        if let Some(orig) = tm.get_tool("bash") {
            let st = Arc::clone(self);
            let orig_handler = orig.handler.clone();
            let handler: SharedToolHandler = Arc::new(move |input, ctx| {
                let st = Arc::clone(&st);
                let orig_handler = orig_handler.clone();
                Box::pin(async move {
                    let command = input
                        .get("command")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    // 注入 staging 环境变量（不覆盖调用方已给的同名项）。
                    let mut rewritten = input.clone();
                    let env = rewritten
                        .as_object_mut()
                        .map(|o| {
                            o.entry("env".to_string())
                                .or_insert_with(|| serde_json::json!({}))
                        })
                        .filter(|v| v.is_object());
                    if let Some(env) = env {
                        if let Some(obj) = env.as_object_mut() {
                            obj.entry("LATTE_STAGING_ROOT".to_string())
                                .or_insert_with(|| serde_json::json!(st.root().to_string_lossy()));
                            obj.entry("LATTE_STAGING_ACTIVE".to_string())
                                .or_insert_with(|| serde_json::json!("1"));
                        }
                    }
                    let touched = st.staged_paths_in_command(&command);
                    let mut out = (orig_handler)(rewritten, ctx).await?;
                    if !touched.is_empty() {
                        let listed = touched
                            .iter()
                            .map(|(rel, staged)| format!("{rel} → {staged}"))
                            .collect::<Vec<_>>()
                            .join("; ");
                        if let Some(obj) = out.as_object_mut() {
                            obj.insert(
                                "stagingNotice".into(),
                                serde_json::json!(format!(
                                    "本 workflow 处于暂存模式，命令里这些路径有**更新的草稿**在暂存区，\
                                     仓库里的版本是旧的：{listed}。读请改用 read 工具（自动 overlay）\
                                     或直接读上面的暂存路径；写请用 write 工具——bash 直接写仓库\
                                     不会进暂存区、也不会被终审后的 promote 带上。"
                                )),
                            );
                        }
                    }
                    Ok(out)
                })
            });
            let mut wrapped = orig;
            wrapped.description = format!(
                "{}（workflow 暂存模式：草稿区在 $LATTE_STAGING_ROOT。\
                 产出文档请用 write 工具——bash 直接写仓库不进暂存区、\
                 终审 promote 也不会带上它。读已被本 run 改过的文件请用 read 工具。）",
                wrapped.description,
            );
            wrapped.handler = handler;
            tm.unregister("bash");
            tm.register(wrapped, None);
        }
    }

    pub(crate) fn prepare_publication(
        &self,
        summary: String,
        keyed_outputs: std::collections::HashMap<String, String>,
    ) -> io::Result<Publication> {
        let mut last = std::collections::BTreeMap::new();
        for entry in self.entries.lock().iter() {
            last.insert(entry.dest_abs.clone(), entry.clone());
        }
        let entries = last
            .into_values()
            .map(|entry| {
                let destination = PathBuf::from(entry.dest_abs);
                let draft = PathBuf::from(entry.staged);
                let digest = file_digest(&draft)?.ok_or_else(|| {
                    io::Error::other(format!("暂存草稿不存在：{}", draft.display()))
                })?;
                if digest != entry.digest {
                    return Err(io::Error::other(format!(
                        "暂存草稿已变化：{}",
                        draft.display()
                    )));
                }
                entry.base.verify(&destination)?;
                Ok(PublishEntry {
                    resolved_destination: entry.base.resolved_destination,
                    destination,
                    draft,
                    digest,
                    previous_digest: entry.base.digest,
                    published: false,
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        let publication = Publication {
            entries,
            summary,
            keyed_outputs,
            completed: false,
        };
        save_staging_record(
            &Publication::path(&self.cwd, &self.workflow_id),
            &publication,
        )?;
        Ok(publication)
    }

    /// 暂存区当前文件数（失败分支的提示文案用）。
    pub fn pending_count(&self) -> usize {
        self.entries.lock().len()
    }

    /// 当前有暂存草稿的目标路径（去重，绝对路径）。
    fn staged_dests(&self) -> Vec<(String, String)> {
        let mut seen: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for e in self.entries.lock().iter() {
            seen.insert(e.dest_abs.clone(), e.staged.clone());
        }
        seen.into_iter().collect()
    }

    /// 一条 shell 命令里提到了哪些「有暂存草稿」的路径。
    ///
    /// 匹配绝对路径与项目相对路径两种写法，且要求命中处是**独立 token**
    /// （两侧是命令分隔符/引号/空白），避免 `a.md` 命中 `xa.md` 或
    /// `a.mdx` 这类前后缀误报。
    fn staged_paths_in_command(&self, command: &str) -> Vec<(String, String)> {
        let mut hits: Vec<(String, String)> = Vec::new();
        for (dest_abs, staged) in self.staged_dests() {
            let rel = Path::new(&dest_abs)
                .strip_prefix(&self.cwd)
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            let candidates: Vec<&str> = match &rel {
                Some(r) => vec![dest_abs.as_str(), r.as_str()],
                None => vec![dest_abs.as_str()],
            };
            if candidates
                .iter()
                .any(|needle| mentions_path_token(command, needle))
            {
                hits.push((rel.unwrap_or_else(|| dest_abs.clone()), staged));
            }
        }
        hits
    }
}

/// `needle` 是否作为独立路径 token 出现在 `haystack` 里。
///
/// 「独立」= 命中处左右不是路径字符（字母数字、`.`、`_`、`-`、`/`）。
/// 这样 `notes/a.md` 不会命中 `notes/a.mdx`，也不会命中 `old_notes/a.md`。
fn mentions_path_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let is_path_char = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/');
    let bytes = haystack.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = haystack[from..].find(needle) {
        let start = from + rel;
        let end = start + needle.len();
        let before_ok = start == 0
            || !haystack[..start]
                .chars()
                .next_back()
                .map(is_path_char)
                .unwrap_or(false);
        let after_ok = end >= bytes.len()
            || !haystack[end..]
                .chars()
                .next()
                .map(is_path_char)
                .unwrap_or(false);
        if before_ok && after_ok {
            return true;
        }
        // 继续找下一个出现位置（按字符边界前进，避免切断 UTF-8）。
        from = end.min(haystack.len());
        while from < haystack.len() && !haystack.is_char_boundary(from) {
            from += 1;
        }
        if from >= haystack.len() {
            break;
        }
    }
    false
}

/// 复制 tools crate `file.rs::parse_path_selector` 的规则（该函数是
/// crate 私有的）：`:N-M`、`:N`、`:N+count`、`:raw`、`:conflicts`
/// 视为行选择器，`\:` 转义字面冒号。
fn split_path_selector(path: &str) -> (&str, Option<&str>) {
    if let Some(pos) = path.rfind(':') {
        let after_colon = &path[pos + 1..];
        if after_colon.starts_with('\\') {
            return (path, None);
        }
        let before = &path[..pos];
        if before.is_empty() {
            return (path, None);
        }
        if after_colon == "raw"
            || after_colon == "conflicts"
            || after_colon
                .chars()
                .all(|c| c.is_ascii_digit() || c == '-' || c == '+' || c == ',')
        {
            return (before, Some(after_colon));
        }
    }
    (path, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use latte_rs_agent_tools::prelude::*;
    use latte_rs_agent_tools::types::ToolExecutionContext;

    /// 生产路径的 tool manager —— 必须经 `build_tool_manager`，不能只
    /// `register_package` 裸包。
    ///
    /// 为什么：批量读契约（`read` 的 `paths` 入口）是
    /// `controller::enrich_tool_for_model` 加的，只在 `build_tool_manager`
    /// 里跑。裸注册出来的 `read` 还是单 `path` 版本，于是「staging 外层包装
    /// 把 `paths` 调用挡在批量适配器之前」这个真实 bug 在测试里根本复现不出来。
    async fn make_tm() -> Arc<dyn ToolManager> {
        crate::controller::build_tool_manager(&["read".into(), "write".into(), "bash".into()])
            .await
            .expect("build_tool_manager")
    }

    fn ctx() -> Option<ToolExecutionContext> {
        Some(ToolExecutionContext::fresh("t", 0))
    }

    /// 带 cwd metadata 的 ctx——与 AgentRunner 生产路径一致（read 的
    /// 相对路径解析走 metadata.cwd，见 tools crate resolve_tool_path）。
    fn ctx_in(cwd: &Path) -> Option<ToolExecutionContext> {
        let mut c = ToolExecutionContext::fresh("t", 0);
        c.metadata = Some(serde_json::json!({"cwd": cwd.to_string_lossy()}));
        Some(c)
    }

    #[test]
    fn staged_path_mirrors_inside_and_outside_cwd() {
        let cwd = PathBuf::from("/proj");
        let st = Staging::new(&cwd, "wf-test");
        assert_eq!(
            st.staged_path(Path::new("/proj/lab/notes/a.md")),
            st.root().join("lab/notes/a.md")
        );
        assert_eq!(
            st.staged_path(Path::new("/tmp/x.md")),
            st.root().join("_ext/tmp/x.md")
        );
        let _ = std::fs::remove_dir_all(st.root());
    }

    #[tokio::test]
    async fn write_redirects_and_read_overlay_hits() {
        let dir = std::env::temp_dir().join(format!("staging-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = Staging::new(&dir, "wf-t1");
        let tm = make_tm().await;
        st.wrap_tools(&tm, "designer");

        // write 落进暂存区，真实位置不存在。
        tm.execute(
            "write",
            serde_json::json!({"path": "notes/plan.md", "content": "草稿v1"}),
            ctx(),
        )
        .await
        .unwrap();
        assert!(!dir.join("notes/plan.md").exists());
        assert!(st.root().join("notes/plan.md").exists());

        // read overlay：请求原路径，读到暂存内容。入口是 `paths`（`path` 已
        // 从模型可见 schema 摘掉），overlay 改写必须发生在批量适配器**之前**
        // ——`wrap_tools` 是外层包装，原来这里硬要求 `path`，导致 staging
        // 启用时任何 `paths` 调用都在到达批量适配器前就报 "path is required"。
        let out = tm
            .execute(
                "read",
                serde_json::json!({"paths": ["notes/plan.md"]}),
                ctx(),
            )
            .await
            .unwrap();
        assert_eq!(out["files"][0]["content"], "草稿v1");
        assert_eq!(
            out["files"][0]["path"], "notes/plan.md",
            "path 要还原成调用方给的原值，不能泄露暂存区路径"
        );
        assert!(out["files"][0]["stagedFrom"].is_string());

        // 行选择器在暂存副本上同样生效。
        tm.execute(
            "write",
            serde_json::json!({"path": "notes/plan.md", "content": "l1\nl2\nl3"}),
            ctx(),
        )
        .await
        .unwrap();
        let out = tm
            .execute(
                "read",
                serde_json::json!({"paths": ["notes/plan.md:2-3"]}),
                ctx(),
            )
            .await
            .unwrap();
        assert_eq!(out["files"][0]["content"], "l2\nl3");

        // 未命中 overlay：读真实 fs。
        std::fs::write(dir.join("real.md"), "真实文件").unwrap();
        let out = tm
            .execute(
                "read",
                serde_json::json!({"paths": ["real.md"]}),
                ctx_in(&dir),
            )
            .await
            .unwrap();
        assert_eq!(out["files"][0]["content"], "真实文件");
        assert!(out["files"][0].get("stagedFrom").is_none());

        // 同一次批量里混合「命中暂存」与「未命中」：各自走各自的来源，
        // 顺序与输入一致。这是外层 overlay + 内层批量最容易错的组合。
        let out = tm
            .execute(
                "read",
                serde_json::json!({"paths": ["notes/plan.md", "real.md"]}),
                ctx_in(&dir),
            )
            .await
            .unwrap();
        assert_eq!(out["count"], 2);
        assert_eq!(out["files"][0]["path"], "notes/plan.md");
        assert!(
            out["files"][0]["stagedFrom"].is_string(),
            "第 1 项命中暂存: {out}"
        );
        assert_eq!(out["files"][1]["content"], "真实文件");
        assert!(
            out["files"][1].get("stagedFrom").is_none(),
            "第 2 项未命中暂存: {out}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn publication_unlocks_even_when_a_duplicate_handle_survives() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let writer = file.reopen().unwrap();
        let next = file.reopen().unwrap();
        writer.try_lock().unwrap();
        let duplicate = writer.try_clone().unwrap();
        let guard = PublicationLock(writer);
        assert!(matches!(next.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(guard);
        next.try_lock().unwrap();
        drop(duplicate);
    }

    #[tokio::test]
    async fn publication_recovers_after_a_rename_and_refuses_an_external_edit() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let id = "wf-restart-publish";
        let staging = Staging::new(cwd, id);
        let tm = make_tm().await;
        staging.wrap_tools(&tm, "writer");
        for name in ["a.md", "b.md"] {
            std::fs::write(cwd.join(name), "previous").unwrap();
            tm.execute(
                "write",
                serde_json::json!({"path": name, "content": "approved"}),
                ctx(),
            )
            .await
            .unwrap();
        }
        let plan = staging
            .prepare_publication("accepted".into(), Default::default())
            .unwrap();
        drop(plan);
        drop(staging);
        // The first rename reached the destination but its progress record did not.
        std::fs::write(cwd.join("a.md"), "approved").unwrap();
        std::fs::write(cwd.join("b.md"), "external edit").unwrap();
        let mut plan = Publication::load(cwd, id).unwrap().unwrap();
        assert!(plan.publish(cwd, id).is_err());
        assert_eq!(
            std::fs::read_to_string(cwd.join("b.md")).unwrap(),
            "external edit"
        );

        std::fs::write(cwd.join("b.md"), "previous").unwrap();
        let mut plan = Publication::load(cwd, id).unwrap().unwrap();
        assert_eq!(plan.publish(cwd, id).unwrap(), 2);
        assert_eq!(
            std::fs::read_to_string(cwd.join("b.md")).unwrap(),
            "approved"
        );
        assert_eq!(plan.summary, "accepted");
        assert!(!cwd.join(".latte/staging").join(id).exists());

        std::fs::write(cwd.join("a.md"), "later revision").unwrap();
        let mut plan = Publication::load(cwd, id).unwrap().unwrap();
        assert_eq!(plan.publish(cwd, id).unwrap(), 2);
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.md")).unwrap(),
            "later revision"
        );
    }

    #[tokio::test]
    async fn promote_moves_last_write_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("staging-promote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = Staging::new(&dir, "wf-t2");
        let tm = make_tm().await;
        st.wrap_tools(&tm, "devops");

        tm.execute(
            "write",
            serde_json::json!({"path": "a.md", "content": "v1"}),
            ctx(),
        )
        .await
        .unwrap();
        tm.execute(
            "write",
            serde_json::json!({"path": "a.md", "content": "v2-final"}),
            ctx(),
        )
        .await
        .unwrap();
        tm.execute(
            "write",
            serde_json::json!({"path": "sub/b.md", "content": "b"}),
            ctx(),
        )
        .await
        .unwrap();

        let mut plan = st
            .prepare_publication("done".into(), Default::default())
            .unwrap();
        assert_eq!(plan.publish(&dir, "wf-t2").unwrap(), 2);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.md")).unwrap(),
            "v2-final"
        );
        assert_eq!(std::fs::read_to_string(dir.join("sub/b.md")).unwrap(), "b");
        // 全部成功 → 暂存目录已清理。
        assert!(!st.root().exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 独立 token 匹配：前后缀不能误报，否则 stagingNotice 会满屏乱挂。
    #[test]
    fn path_token_matching_avoids_prefix_and_suffix_false_positives() {
        assert!(mentions_path_token("cat notes/a.md", "notes/a.md"));
        assert!(mentions_path_token("wc -l 'notes/a.md'", "notes/a.md"));
        assert!(mentions_path_token("cat notes/a.md | head", "notes/a.md"));
        assert!(mentions_path_token("notes/a.md", "notes/a.md"));
        // 后缀更长 → 不算命中。
        assert!(!mentions_path_token("cat notes/a.mdx", "notes/a.md"));
        // 前缀更长 → 不算命中。
        assert!(!mentions_path_token("cat old_notes/a.md", "notes/a.md"));
        assert!(!mentions_path_token("cat xnotes/a.md", "notes/a.md"));
        // 第一处是误报、第二处是真命中 → 仍应命中。
        assert!(mentions_path_token(
            "cat notes/a.mdx && cat notes/a.md",
            "notes/a.md"
        ));
        assert!(!mentions_path_token("anything", ""));
        // 非 ASCII 不能把 UTF-8 切断（走 char 边界前进）。
        assert!(mentions_path_token("cat 文档/说明.md", "文档/说明.md"));
        assert!(!mentions_path_token("cat 文档/说明.mdx", "文档/说明.md"));
    }

    /// bash 感知 staging：注入 LATTE_STAGING_ROOT，且命令碰到有草稿的
    /// 路径时挂 stagingNotice。
    ///
    /// 回归动机：此前 bash 完全不知道 staging 存在 —— `read` 给的是本
    /// run 的草稿，`bash cat` 同一路径给的是仓库旧版本，两个通道对同一
    /// 文件给出不同答案，模型无从察觉。
    #[tokio::test]
    async fn bash_sees_staging_env_and_gets_notice_for_staged_paths() {
        let dir = std::env::temp_dir().join(format!("staging-bash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 仓库里已有旧版本，暂存区有新草稿 —— 正是会读错的场景。
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        std::fs::write(dir.join("notes/plan.md"), "仓库里的旧版本").unwrap();

        let st = Staging::new(&dir, "wf-bash");
        let tm = make_tm().await;
        st.wrap_tools(&tm, "programmer");

        // 1) 环境变量注入：命令能读到 LATTE_STAGING_ROOT。
        let out = tm
            .execute(
                "bash",
                serde_json::json!({
                    "command": "printf %s \"$LATTE_STAGING_ROOT|$LATTE_STAGING_ACTIVE\"",
                    "cwd": dir.to_string_lossy(),
                }),
                ctx(),
            )
            .await
            .expect("bash ok");
        let stdout = out["stdout"].as_str().unwrap_or_default();
        assert_eq!(
            stdout,
            format!("{}|1", st.root().to_string_lossy()),
            "bash 必须能看到暂存区位置: {stdout}"
        );
        // 没碰到草稿路径 → 不挂通知（避免噪音）。
        assert!(out.get("stagingNotice").is_none());

        // 2) 写一份草稿，然后 bash 去读同一路径。
        tm.execute(
            "write",
            serde_json::json!({"path": "notes/plan.md", "content": "草稿新版本"}),
            ctx(),
        )
        .await
        .unwrap();

        let out = tm
            .execute(
                "bash",
                serde_json::json!({
                    "command": "cat notes/plan.md",
                    "cwd": dir.to_string_lossy(),
                }),
                ctx(),
            )
            .await
            .expect("bash ok");
        // bash 如实读到仓库旧版本（我们不改写命令）——
        assert_eq!(out["stdout"].as_str().unwrap_or_default(), "仓库里的旧版本");
        // ——但必须明确告知权威版本在暂存区，否则模型会拿旧内容当真。
        let notice = out["stagingNotice"]
            .as_str()
            .expect("碰到有草稿的路径必须挂 stagingNotice");
        assert!(notice.contains("notes/plan.md"), "{notice}");
        assert!(
            notice.contains(
                &st.root()
                    .join("notes/plan.md")
                    .to_string_lossy()
                    .to_string()
            ),
            "通知要给出暂存路径，模型才能直接去读: {notice}"
        );

        // 3) 不相关的命令不挂通知。
        let out = tm
            .execute(
                "bash",
                serde_json::json!({"command": "echo hi", "cwd": dir.to_string_lossy()}),
                ctx(),
            )
            .await
            .unwrap();
        assert!(out.get("stagingNotice").is_none(), "无关命令不该有噪音");

        // 4) 调用方自带 env 不被覆盖。
        let out = tm
            .execute(
                "bash",
                serde_json::json!({
                    "command": "printf %s \"$LATTE_STAGING_ROOT\"",
                    "cwd": dir.to_string_lossy(),
                    "env": {"LATTE_STAGING_ROOT": "/caller/wins"},
                }),
                ctx(),
            )
            .await
            .unwrap();
        assert_eq!(out["stdout"].as_str().unwrap_or_default(), "/caller/wins");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 描述里必须写清 bash 与 staging 的关系 —— 模型只读描述。
    #[tokio::test]
    async fn bash_description_states_the_staging_rule() {
        let dir = std::env::temp_dir().join(format!("staging-bashdesc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = Staging::new(&dir, "wf-bashdesc");
        let tm = make_tm().await;
        st.wrap_tools(&tm, "programmer");
        let desc = tm.get_tool("bash").expect("bash 已注册").description;
        assert!(desc.contains("LATTE_STAGING_ROOT"), "{desc}");
        assert!(desc.contains("write"), "要指明产文档该用 write: {desc}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selector_split_matches_tools_crate_rules() {
        assert_eq!(split_path_selector("a.md"), ("a.md", None));
        assert_eq!(split_path_selector("a.md:2-5"), ("a.md", Some("2-5")));
        assert_eq!(split_path_selector("a.md:raw"), ("a.md", Some("raw")));
        assert_eq!(split_path_selector("a.md:3+10"), ("a.md", Some("3+10")));
        assert_eq!(split_path_selector("a:name.md"), ("a:name.md", None));
    }
}
