//! 协议无关的 UI 后端 API（契约 C1 的 Rust 半区）。
//!
//! 这里集中了原 REST handlers 里与 HTTP 无关的全部逻辑：axum
//! （`crate::handlers`）只是参数提取 + 状态码映射的薄壳；Tauri 适配器
//! （latte-code-editor `chat_panel/ui_adapter.rs`）直接调用本模块，
//! 经 `ui_*` 命令与 `ui:chat_event` / `ui:self_loop_event` 事件驱动同
//! 一个前端。路由语义（含状态码）经 [`ApiError::status`] 保真。
//!
//! 所有函数都操作 [`crate::UiBackend`]（一个工作区一个容器）。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use latte_agent_core::config::{AgentConfig, ConfigLayer, ModelDef};
use latte_agent_core::controller::{ChatEvent, RoleInfo};
use latte_agent_core::workflow::{
    load_checkpoint, load_workflow, run_workflow, run_workflow_resume, WorkflowRunContext,
};
use latte_ai::params::GenerateParams;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::role_graph::RoleGraph;
use crate::sessions::{create_forked_handle, create_session_handle, SessionHandle};
use crate::workflows::{self, ValidateResponse, WorkflowDetail, WorkflowForm, WorkflowSummary};
use crate::UiBackend;

pub use crate::self_loop::SelfLoopEvent;

// ─── Error ────────────────────────────────────────────────────────

/// 协议无关错误：`status` 保留 HTTP 语义（axum 壳映射回 StatusCode），
/// `message` 为人类可读原因。Tauri 侧一般只取 `message`。
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl ApiError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: 400,
            message: message.into(),
        }
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: 404,
            message: message.into(),
        }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: 500,
            message: message.into(),
        }
    }
}

impl From<ApiError> for (axum::http::StatusCode, String) {
    fn from(e: ApiError) -> Self {
        (
            axum::http::StatusCode::from_u16(e.status)
                .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR),
            e.message,
        )
    }
}

// ─── Sessions ─────────────────────────────────────────────────────

/// `GET /api/session?id=...` 与 `POST /api/sessions` 的返回。
/// 前端把 `session_id` 当 localStorage key 用。
#[derive(Serialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub role: String,
    pub model: Option<String>,
    pub tier: String,
    /// All sessions the caller could switch to (sidebar).
    pub available_sessions: Vec<SessionSummary>,
    pub available_roles: Vec<RoleInfo>,
    /// true = 当前 session 处于用户按 ⏸ 的暂停状态。
    #[serde(default)]
    pub is_paused: bool,
    /// true = 本进程里这个 session 正有一条 workflow 在跑。
    /// 刷新页面时历史里会留下「有 Started 无 Finished」，前端靠这个
    /// 区分「还在跑」和「进程死了该点继续」。
    #[serde(default)]
    pub workflow_active: bool,
}

/// 侧栏轻量条目 — `GET /api/sessions` 返回，也内嵌在 [`SessionInfo`]。
#[derive(Serialize)]
pub struct SessionSummary {
    pub session_id: String,
    /// First user message, truncated, used as the human label.
    pub preview: String,
    /// User-assigned display name (POST /api/session/label). `None`
    /// until the user renames the session.
    pub label: Option<String>,
    pub initial_role: String,
    pub created_at_unix_ms: u64,
    pub last_activity_unix_ms: u64,
    /// true = 本 session 是从 ui-sessions 落盘恢复的（可见历史早于
    /// 本次进程启动；agent 上下文从空开始，首个 chat/subscribe 时
    /// 懒 spawn controller）。
    pub restored: bool,
    /// true = 该 session 处于用户按 ⏸ 的暂停状态（未暂停 / controller
    /// 尚未 spawn / 侧栏未显示暂停 badge）。
    #[serde(default)]
    pub is_paused: bool,
}

pub fn list_sessions(b: &UiBackend) -> Vec<SessionSummary> {
    let map = b.sessions.read();
    let now = Instant::now();
    let mut out: Vec<SessionSummary> = map
        .values()
        .map(|h| SessionSummary {
            session_id: h.session_id.clone(),
            preview: h
                .first_user_msg
                .lock()
                .clone()
                .unwrap_or_else(|| "(no user message yet)".into()),
            label: h.label.lock().clone(),
            initial_role: h.initial_role.clone(),
            created_at_unix_ms: millis_from_now(now, h.created_at),
            last_activity_unix_ms: millis_from_now(now, *h.last_activity.lock()),
            restored: h.restored,
            is_paused: h
                .try_controller()
                .map(|c| c.is_session_paused())
                .unwrap_or(false),
        })
        .collect();
    // last_activity_unix_ms 存的是"距上次活动的毫秒数"（age），越小越
    // 新。按 age 升序排，最近活跃的 session 排最前。
    out.sort_by(|a, b| a.last_activity_unix_ms.cmp(&b.last_activity_unix_ms));
    out
}

/// 分配一个新 session（含专属 ChatController）。调用方（HTTP 壳 /
/// Tauri 适配器）拿到返回后通常还要接事件转发（[`subscribe_session`]）。
pub async fn create_session(b: &UiBackend) -> Result<SessionInfo, ApiError> {
    create_session_in(b, None).await
}

/// 面向用户的新建会话：为它按 session id 建独立工作空间（git 仓库 → worktree，
/// 否则空目录），删除会话时随之删除。建失败降级为项目 cwd，不阻断。
pub async fn create_session_with_workspace(b: &UiBackend) -> Result<SessionInfo, ApiError> {
    let session_id = crate::allocate_session_id();
    let cwd = b.cwd.clone();
    let sid = session_id.clone();
    let ws = tokio::task::spawn_blocking(move || {
        latte_agent_core::task_worktree::TaskWorktree::create_session_workspace(&cwd, &sid)
    })
    .await
    .ok()
    .and_then(|r| {
        r.map_err(|e| eprintln!("[sessions] 建会话工作空间失败，退回项目目录: {e}"))
            .ok()
    });
    // linked worktree 的索引文件与主仓不同，必须在树建好后单独预热。
    // 不等待：聊天、read、search 均可立即使用；图模式会按需有限等待同一任务。
    if let Some(worktree) = ws.as_deref() {
        latte_agent_core::code_graph_index::start_background_build(worktree);
    }
    create_session_with_id(b, session_id, ws.as_deref()).await
}

/// [`create_session`] 的隔离版：`agent_cwd` 指定 agent 的工具工作目录
/// （任务隔离 worktree 的根）。会话日志仍落在项目 cwd 下——worktree 会被
/// cleanup 删掉，日志不能跟着走。
pub async fn create_session_in(
    b: &UiBackend,
    agent_cwd: Option<&std::path::Path>,
) -> Result<SessionInfo, ApiError> {
    create_session_with_id(b, crate::allocate_session_id(), agent_cwd).await
}

async fn create_session_with_id(
    b: &UiBackend,
    session_id: String,
    agent_cwd: Option<&std::path::Path>,
) -> Result<SessionInfo, ApiError> {
    let handle = create_session_handle(
        session_id.clone(),
        &b.initial_role,
        &b.merged,
        &b.resolver,
        &b.cwd,
        agent_cwd,
        None,
        None,
        &b.subsession_store,
    )
    .await
    .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    let h = Arc::new(handle);
    let resp = SessionInfo {
        session_id: h.session_id.clone(),
        role: h.initial_role.clone(),
        model: None,
        tier: "auto".into(),
        available_sessions: vec![SessionSummary {
            session_id: h.session_id.clone(),
            preview: "(new)".into(),
            label: None,
            initial_role: h.initial_role.clone(),
            created_at_unix_ms: 0,
            last_activity_unix_ms: 0,
            restored: h.restored,
            is_paused: false,
        }],
        available_roles: build_role_info(&b.merged.read()),
        is_paused: false,
        workflow_active: false,
    };
    b.sessions.write().insert(h.session_id.clone(), h);
    Ok(resp)
}

/// `POST /api/sessions/fork` — 从某个 session 的对话某一点分叉出一个
/// 新 session。`events` 是源 session 可见历史的前缀（前端 JSON 的
/// ChatEvent，含被右键那条消息为止），既作为新 session 的可见历史
/// （写内存 event_log + 落盘），又用来重建 agent 上下文
/// （UserMessage → user、完成的 RoleTurn → assistant），让分叉出来的
/// 会话记得分叉点之前的讨论。用于"探索项目后分叉去做不同功能"。
pub async fn fork_session(
    b: &UiBackend,
    source_session_id: &str,
    events: Vec<serde_json::Value>,
) -> Result<SessionInfo, ApiError> {
    // A fork must publish its workspace reference before deletion can release it.
    let _workspace_guard = b.session_fork_delete.read().await;
    // 源 session 必须存在（拿 initial_role + label 派生）。
    let src = resolve_session(b, Some(source_session_id))?;
    let initial_role = src.initial_role.clone();

    // 可见历史：每个事件序列化成一行（与 event_log 落盘格式一致）。
    let event_lines: Vec<String> = events.iter().map(|v| v.to_string()).collect();

    // agent 上下文与冷启动恢复共用同一转换规则，避免 fork/restore
    // 对 partial、advisor、subsession 回合的过滤逐渐漂移。
    let initial_history = crate::sessions::initial_history_from_event_log(&event_lines);

    // 侧栏预览：第一条 UserMessage 的前 80 字符（与 chat_send 一致）。
    let first_user_msg = events.iter().find_map(|v| {
        if v.get("type").and_then(|t| t.as_str()) != Some("UserMessage") {
            return None;
        }
        let t = v.get("text").and_then(|x| x.as_str())?;
        Some(t.chars().take(80).collect::<String>())
    });

    // 标签：🍴 + 源 session 的标签/预览，方便在侧栏识别分叉。
    let src_base = src
        .label
        .lock()
        .clone()
        .or_else(|| src.first_user_msg.lock().clone())
        .unwrap_or_else(|| initial_role.clone());
    let label = Some(format!(
        "🍴 {}",
        src_base.chars().take(40).collect::<String>()
    ));

    // 隔离会话的 fork 继承它的工作树：分叉出来的会话必须看到与继承的对话
    // 历史一致的文件状态。工作树已被回收（任务归档过）时退回项目 cwd。
    let src_agent_cwd = src.agent_cwd();
    let inherited_cwd = if src_agent_cwd != b.cwd && src_agent_cwd.is_dir() {
        Some(src_agent_cwd.as_path())
    } else {
        None
    };
    let handle = create_forked_handle(
        crate::allocate_session_id(),
        &initial_role,
        &b.merged,
        &b.resolver,
        &b.cwd,
        inherited_cwd,
        inherited_cwd.and_then(|cwd| session_workspace_owner(b, &src, cwd)),
        &b.subsession_store,
        event_lines,
        initial_history,
        first_user_msg.clone(),
        label.clone(),
    )
    .await
    .map_err(|e| ApiError::internal(format!("fork session: {e}")))?;

    let h = Arc::new(handle);
    let resp = SessionInfo {
        session_id: h.session_id.clone(),
        role: h.initial_role.clone(),
        model: None,
        tier: "auto".into(),
        available_sessions: vec![SessionSummary {
            session_id: h.session_id.clone(),
            preview: first_user_msg.unwrap_or_default(),
            label,
            initial_role: h.initial_role.clone(),
            created_at_unix_ms: 0,
            last_activity_unix_ms: 0,
            restored: false,
            is_paused: false,
        }],
        available_roles: build_role_info(&b.merged.read()),
        is_paused: h
            .try_controller()
            .map(|c| c.is_session_paused())
            .unwrap_or(false),
        workflow_active: false,
    };
    b.sessions.write().insert(h.session_id.clone(), h);
    Ok(resp)
}

/// Helper: turns `now - earlier` into a unix-millis duration, useful
fn millis_from_now(now: Instant, earlier: Instant) -> u64 {
    // `Duration` doesn't expose `.map`. Compute ms in one shot and
    // saturate on the unwrap (`Instant::duration_since` only fails
    // when `earlier > now` because the system clock jumped back).
    let d = now.saturating_duration_since(earlier);
    d.as_millis() as u64
}

/// Lookup the SessionHandle for a request, or return 404.
fn resolve_session(
    b: &UiBackend,
    session_id: Option<&str>,
) -> Result<Arc<SessionHandle>, ApiError> {
    let id = session_id.ok_or_else(|| ApiError::bad_request("missing session_id"))?;
    let map = b.sessions.read();
    map.get(id)
        .cloned()
        .ok_or_else(|| ApiError::not_found(format!("session_id {id:?} not found")))
}

pub fn get_session(b: &UiBackend, id: &str) -> Result<SessionInfo, ApiError> {
    let h: Arc<SessionHandle> = {
        let map = b.sessions.read();
        map.get(id).cloned()
    }
    .ok_or_else(|| ApiError::not_found(format!("session {id} unknown")))?;
    let label = h.label.lock().clone();
    Ok(SessionInfo {
        session_id: h.session_id.clone(),
        role: h.initial_role.clone(),
        model: None,
        tier: "auto".into(),
        available_sessions: vec![SessionSummary {
            session_id: h.session_id.clone(),
            preview: {
                let g = h.first_user_msg.lock();
                g.clone().unwrap_or_default()
            },
            label,
            initial_role: h.initial_role.clone(),
            created_at_unix_ms: millis_from_now(Instant::now(), h.created_at),
            last_activity_unix_ms: {
                let g = h.last_activity.lock();
                millis_from_now(Instant::now(), *g)
            },
            restored: h.restored,
            is_paused: h
                .try_controller()
                .map(|c| c.is_session_paused())
                .unwrap_or(false),
        }],
        available_roles: build_role_info(&b.merged.read()),
        is_paused: h
            .try_controller()
            .map(|c| c.is_session_paused())
            .unwrap_or(false),
        workflow_active: session_workflow_active(b, id),
    })
}

fn session_workflow_active(b: &UiBackend, session_id: &str) -> bool {
    b.session_workflows
        .read()
        .get(session_id)
        .is_some_and(|f| !f.load(std::sync::atomic::Ordering::Relaxed))
}

/// `GET /api/session/history?id=...` — 回放归档的 ChatEvent 前端 JSON
/// （event_log 环形缓冲），切 tab 回来时恢复聊天内容用。
pub fn session_history(b: &UiBackend, id: &str) -> Result<Vec<serde_json::Value>, ApiError> {
    let h: Arc<SessionHandle> = {
        let map = b.sessions.read();
        map.get(id).cloned()
    }
    .ok_or_else(|| ApiError::not_found(format!("session {id} unknown")))?;
    let events: Vec<serde_json::Value> = h
        .event_log
        .read()
        .iter()
        .filter_map(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .collect();
    Ok(events)
}

fn session_workspace_owner(b: &UiBackend, handle: &SessionHandle, root: &Path) -> Option<String> {
    if let Some(owner) = handle.workspace_owner() {
        return Some(owner);
    }
    // Old fork metadata persisted only the cwd. Match the names used by ordinary
    // workspaces and keep task-owned trees on their existing cleanup path.
    let owner = root.file_name()?.to_str()?;
    if owner == handle.session_id && root != b.cwd {
        return Some(owner.into());
    }
    let mut parts = owner.strip_prefix("ui-")?.split('-');
    let pid = parts.next()?.parse::<u32>().ok()?;
    let timestamp = parts.next()?.parse::<u64>().ok()?;
    let seq = parts.next()?;
    if pid != 0 && timestamp != 0
        && seq.strip_prefix('w').unwrap_or(seq).parse::<u64>().is_ok()
        && parts.next().is_none()
        && b.tasks.read().task_owning_worktree(root).is_none()
    {
        return Some(owner.into());
    }
    None
}

/// 删除 session：停掉它的 controller（恢复未激活的 no-op）并删
/// 落盘文件。UI 在删除当前活跃 session 之前会先切到别的 session
/// （或新建一个）。
pub async fn delete_session(b: &UiBackend, id: &str) -> Result<(), ApiError> {
    let _workspace_guard = b.session_fork_delete.write().await;
    let removed = b.sessions.write().remove(id);
    match removed {
        Some(h) => {
            // session 没了，它的未处理弹框快照也该走：PROMPTS 是进程级
            // 全局表，不清就随进程生命周期泄漏。要在 abort 之前取
            // sender（abort 后 controller 可能已不可用）。
            if let Some(c) = h.try_controller() {
                latte_agent_core::choice::clear_prompts_for_channel(&c.event_sender());
            }
            h.abort_if_spawned().await;
            // 连带取消该 session 事件流上正在跑的 workflow（续跑 run /
            // 任务看板派发的 run）—— 它**不**走 controller 的
            // cancel_flag，有自己的句柄，`abort_if_spawned` 掐不到它。
            // 漏了这一步的后果：删掉的会话在后台继续调模型、继续写
            // `.latte/` 产物、往已无订阅者的 broadcast 发事件，而 map
            // 里那条 guard 也永久残留。与 `chat_abort` 保持一致。
            if let Some(flag) = b.session_workflows.write().remove(id) {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            // 任务看板派发的 workflow 只登记在 tasks.workflow_cancels，
            // 与 chat_abort 一样按 session 反查后翻旗标。
            {
                let owner = b.tasks.read().task_owning_active_session(id);
                if let Some(task_id) = owner {
                    b.tasks.write().flip_workflow_cancel(&task_id);
                }
            }
            h.delete_files();
            let agent_cwd = h.agent_cwd();
            // Worktrees normally link .latte to the project, but restored
            // sessions and independent workspaces can have two state roots.
            let remove_state = |cwd: &std::path::Path| {
                latte_agent_core::pending_ask::remove_for_session(cwd, id);
                latte_agent_core::delegate_recovery::remove_session(cwd, id);
                latte_agent_core::workflow::remove_session_runs(cwd, id);
            };
            remove_state(&b.cwd);
            if agent_cwd != b.cwd {
                let shared = matches!(
                    (b.cwd.join(".latte").canonicalize(), agent_cwd.join(".latte").canonicalize()),
                    (Ok(project), Ok(workspace)) if project == workspace
                );
                if !shared {
                    remove_state(&agent_cwd);
                }
            }
            // 独立工作空间（普通 session 按 id 建；fork 会继承源 session 的目录，
            // 仍有其它 session 在用时不删）。
            if !b
                .sessions
                .read()
                .values()
                .any(|o| o.agent_cwd() == agent_cwd)
            {
                if let Some(owner) = session_workspace_owner(b, &h, &agent_cwd) {
                    if let Some(branch) =
                        latte_agent_core::task_worktree::TaskWorktree::remove_session_workspace(
                            &b.cwd, &owner, &agent_cwd,
                        )
                    {
                        eprintln!("[sessions] 会话 {owner} 有未合并的改动，已保留在分支 {branch}");
                    }
                }
            }
            // 任务隔离会话：连它的 worktree 一起回收（树 + 分支）。
            crate::tasks::reclaim_session_worktree(b, &agent_cwd).await;
            // 联删 subagent 落盘文件（与主 session 文件同生命周期）：
            // `<ui-sessions>/<sid>/` 整目录 rm + 索引清掉 + 内存
            // entries 清掉。最佳努力，错误已在 store 内部 warn。
            b.subsession_store.delete_for_session(id);
            Ok(())
        }
        None => Err(ApiError::not_found(format!("session {id} unknown"))),
    }
}

/// `session_workflows` 的 at-most-one guard 的 RAII 释放器。
///
/// 必须是 RAII 而不是「await 之后 remove」：workflow 执行链上任意
/// panic 都会 unwind 跳过手写的 remove，留下 `flag=false` 的僵尸条目，
/// 而 409 的判据正是 `!flag.load()` —— 该 session 之后所有续跑永远 409。
pub(crate) struct SessionWorkflowGuard {
    runs: Arc<parking_lot::RwLock<std::collections::HashMap<String, Arc<AtomicBool>>>>,
    session_id: String,
    owner: Arc<AtomicBool>,
}

/// 把正在跑的 workflow 登记到 session 的 at-most-one 表。
/// 看板派发与断点续跑共用这张表：活着的登记让续跑 409，避免刷新后
/// 点「继续」再拉起一条并行流水线。
pub(crate) fn hold_session_workflow(
    b: &UiBackend,
    session_id: &str,
    cancel: Arc<AtomicBool>,
) -> Result<SessionWorkflowGuard, ApiError> {
    let mut runs = b.session_workflows.write();
    if let Some(flag) = runs.get(session_id) {
        if !flag.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(ApiError {
                status: 409,
                message: "a workflow is already running on this session".into(),
            });
        }
    }
    runs.insert(session_id.to_string(), cancel.clone());
    Ok(SessionWorkflowGuard {
        runs: b.session_workflows.clone(),
        session_id: session_id.to_string(),
        owner: cancel,
    })
}

impl Drop for SessionWorkflowGuard {
    fn drop(&mut self) {
        let mut runs = self.runs.write();
        if runs
            .get(&self.session_id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.owner))
        {
            runs.remove(&self.session_id);
        }
    }
}

/// 重命名 session。空/纯空白 label 清除自定义名，回退到 preview。
/// 同时尾加一条 meta 覆盖行落盘（恢复时最后一条 meta 生效）。
pub fn set_session_label(b: &UiBackend, session_id: &str, label: &str) -> Result<(), ApiError> {
    let h = resolve_session(b, Some(session_id))?;
    let trimmed = label.trim();
    let new_label = if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(60).collect())
    };
    h.set_label(new_label);
    h.touch();
    Ok(())
}

/// 把"已有工作负载"的 session 立即落盘（meta 行 + label 进
/// ui-sessions/）。任务看板派发后调用：此前 session 要等首个
/// ChatEvent 归档才 promote，若服务器在这窗口内重启，tmp 壳被
/// `clean_tmp` 清掉，任务 runs[] 里的 session_id 就变成了 404——
/// 「查看对话」点开是空/报错。materialize 之后重启能恢复 session
/// 元数据（label、agent_cwd），查看对话正常。
pub async fn materialize_session(b: &UiBackend, id: &str) -> Result<(), ApiError> {
    let h = resolve_session(b, Some(id))?;
    ensure_session_persisted(&h).await
}

async fn ensure_session_persisted(h: &Arc<SessionHandle>) -> Result<(), ApiError> {
    let session = h.clone();
    tokio::task::spawn_blocking(move || session.materialize())
        .await
        .map_err(|e| ApiError::internal(format!("保存会话任务失败：{e}")))?
        .map_err(|e| ApiError::internal(format!("无法保存会话 {}：{e}", h.session_id)))
}

/// 订阅某 session 的 ChatEvent broadcast（只拿得到订阅之后的事件；
/// 恢复 session 在此时懒 spawn controller）。Tauri 适配器用它把事件
/// 转发成 `ui:chat_event`；HTTP 的 SSE handler 走的是同一通道。事件
/// 转前端 JSON 用
/// `latte_agent_core::event_json::chat_event_to_frontend_json`（契约 C2）。
pub async fn subscribe_session(
    b: &UiBackend,
    id: &str,
) -> Result<broadcast::Receiver<ChatEvent>, ApiError> {
    let h = resolve_session(b, Some(id))?;
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    Ok(controller.subscribe())
}

/// 订阅时要补发的「仍未被用户处理」的弹框事件。
///
/// broadcast 没有回放：弹框发出的那一刻若本 session 没有 SSE 订阅者
/// （用户切到别的 session、关了 tab、EventSource 正在重连），或
/// broadcast 落后（`Lagged` 掉的那几条既不进这条 SSE、也不进 archiver
/// 的 event_log，连历史里都没有），这个弹框就再也不会出现。对阻塞
/// ask 来说等于会话永久卡死；对 plan 弹窗来说等于任务清单卡在
/// PendingApproval 而用户没有入口导入。所以新连接必须补一遍。
///
/// 两类都补：
/// - 阻塞 ask（`choice::PENDING`，有等待方，答完即销账）；
/// - 非阻塞弹框（`choice::PROMPTS`：fire-and-forget ask、
///   `PlanProposed`），由前端提交/跳过（`prompt-dismiss`）或任务导入
///   （带 plan_id）销账。
///
/// 只补发**属于本 session 事件通道**的挂起项（`same_channel` 判归属），
/// 不会把别的会话的问题弹到这里。已处理的不在表里，因此不会补出僵尸
/// 弹框。
///
/// 走 SSE 流的私有前缀而不是 `event_sender().send()` 重播：重播会被
/// archiver 再归档一次，history 里出现重复弹框。
pub async fn pending_choice_events(b: &UiBackend, id: &str) -> Result<Vec<ChatEvent>, ApiError> {
    let h = resolve_session(b, Some(id))?;
    // 已 spawn 才可能有挂起弹框；未激活的恢复 session 直接空。
    let Some(controller) = h.try_controller() else {
        return Ok(vec![]);
    };
    Ok(latte_agent_core::choice::pending_dialogs_for_channel(
        &controller.event_sender(),
    ))
}

/// 本 session 需要补发的弹框事件（前端事件 JSON），**含跨进程孤儿**。
///
/// 与 [`pending_choice_events`] 的区别：那个只看内存表，进程一重启就
/// 是空的。这里还会读 `<cwd>/.latte/pending-asks/` 里落盘的挂起阻塞
/// ask（[`latte_agent_core::pending_ask`]）—— 重启后弹框能重新弹出来
/// 且**真的可答**，靠的就是这一份。
///
/// 内存项优先：同一个 `choice_id` 既在内存又在盘上时（正常运行中的
/// run），只发内存那份，避免同一问题渲染两次。
/// `GET /api/goal` —— 本 session 的 goal 层完成契约快照。
///
/// 形状：`{"goal": null}` 或
/// `{"goal": {id, revision, objective, phase, blocked_reason?, round,
/// max_rounds, rounds_remaining, tokens_used, token_budget?,
/// tokens_remaining?}, "auto_continuation": true|false}`
///
/// `auto_continuation` 是**进程本地**的 activation（不持久化）——它与
/// `phase` 正交：目标可以是 `active` 而续跑是关的（典型场景：进程刚重启，
/// 目标从盘上载回但一律 disarmed，等用户显式 resume）。UI 必须把这两个
/// 维度分开显示，否则用户看到「active」却发现它不动，无从理解。
///
/// controller 还没起（session 从未跑过）时**不 spawn** 一个：读操作不该
/// 有副作用。这种情况下退回读盘上的快照，读不到就返回 `{"goal": null}`。
pub async fn goal_snapshot_json(b: &UiBackend, id: &str) -> Result<serde_json::Value, ApiError> {
    let h = resolve_session(b, Some(id))?;
    let view = |g: &latte_agent_core::goal::Goal| {
        serde_json::json!({
            "id": g.id,
            "revision": g.revision,
            "objective": g.objective,
            "phase": g.phase.as_str(),
            "blocked_reason": g.blocked_reason,
            "round": g.rounds_started,
            "max_rounds": g.max_rounds,
            "rounds_remaining": g.rounds_remaining(),
            "tokens_used": g.tokens_used,
            "token_budget": g.token_budget,
            "tokens_remaining": g.tokens_remaining(),
        })
    };
    if let Some(controller) = h.controller_if_running() {
        let state = controller.goal_state();
        let (goal, act) = {
            let g = state.read();
            (g.current(), g.activation())
        };
        return Ok(serde_json::json!({
            "goal": goal.as_ref().map(view),
            "auto_continuation": matches!(act, latte_agent_core::goal::GoalActivation::Armed),
        }));
    }
    // 没有活 controller：读盘。载回的目标按定义是 disarmed。
    let cwd = h.cwd();
    let goal = latte_agent_core::goal::load(&cwd, id);
    Ok(serde_json::json!({
        "goal": goal.as_ref().map(view),
        "auto_continuation": false,
    }))
}

// A session may contain multiple paused workflows. A retained question can
// locate a run after log compaction, but cannot override a terminal status.
#[derive(Default)]
struct DecisionHistory {
    candidates: HashMap<String, bool>,
    prompts: HashMap<String, String>,
}

impl DecisionHistory {
    fn from_log(log: &[String]) -> Self {
        let mut history = Self::default();
        for line in log {
            if !line.contains("WorkflowFinished") && !line.contains("WorkflowStarted")
                && !line.contains("ChoiceRequested")
            {
                continue;
            }
            let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            match event["type"].as_str() {
                Some("WorkflowStarted") => {
                    if let Some(run) = event["wf_id"].as_str() {
                        history.candidates.entry(run.into()).or_insert(true);
                    }
                }
                Some("WorkflowFinished") => {
                    let Some(run) = event["wf_id"].as_str() else { continue };
                    let Some(status) = event["status"].as_str() else { continue };
                    let open = status == "failed"
                        || latte_agent_core::workflow::workflow_is_waiting_for_decision(status);
                    history.candidates.insert(run.into(), open);
                }
                Some("ChoiceRequested") if event["wait"] == true => {
                    let Some(choice) = event["choice_id"].as_str() else { continue };
                    let run = match event["layout"].as_str() {
                        Some("workflow-timeout") => choice.strip_prefix("timeout-"),
                        Some("workflow-review") => choice.strip_prefix("book-review-"),
                        _ => None,
                    };
                    if let Some(run) = run {
                        history.candidates.entry(run.into()).or_insert(true);
                        history.prompts.insert(choice.into(), line.clone());
                    }
                }
                _ => {}
            }
        }
        history
    }
}

pub async fn pending_dialog_events_json(
    b: &UiBackend,
    id: &str,
) -> Result<Vec<serde_json::Value>, ApiError> {
    let session = resolve_session(b, Some(id))?;
    let cwd = session.agent_cwd();
    if !session.try_controller().is_some_and(|controller| controller.has_active_workflow()) {
        let log = session.event_log.clone();
        let workspace = cwd.clone();
        let owner = id.to_owned();
        if let Err(error) = tokio::task::spawn_blocking(move || {
            let mut history = DecisionHistory::from_log(&log.read());
            for (run, open) in history.candidates {
                if !open { continue; }
                latte_agent_core::pending_ask::recover_session_decision_with_history(
                    &workspace, &owner, &run, |choice_id| history.prompts.remove(choice_id),
                );
            }
        }).await {
            eprintln!("[ui-choice] could not restore decisions for {id}: {error}");
        }
        if let Some(record) = latte_agent_core::pending_ask::answered_for_session(&cwd, id).first() {
            if let Err(error) = spawn_workflow_resume_for_choice(
                b, id, Some(record.wf_id.clone()), None, Some(&record.choice_id),
            ).await {
                if error.status != 409 {
                    eprintln!(
                        "[ui-choice] recovery for {} in {id} remains pending: {}",
                        record.wf_id, error.message
                    );
                }
            }
        }
    }
    let live = pending_choice_events(b, id).await.unwrap_or_default();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<serde_json::Value> = Vec::new();
    for ev in &live {
        // 内存表里已有的 id 都要记下：下面读盘时同 id 跳过，否则同一个
        // 弹框在「内存 + 落盘」都命中时会被返回两份。
        // PlanProposed 的键是 plan_id（与 register_prompt 的登记键一致），
        // 漏掉它会让「添加任务」弹窗在同进程内重复补发。
        match ev {
            ChatEvent::ChoiceRequested { choice_id, .. } => {
                seen.insert(choice_id.clone());
            }
            ChatEvent::PlanProposed { plan_id, .. } => {
                if crate::tasks::recover_plan_import(b, id, plan_id) {
                    continue;
                }
                seen.insert(plan_id.clone());
            }
            _ => {}
        }
        if let Ok(json) = latte_agent_core::event_json::chat_event_to_frontend_json(ev) {
            if let Ok(v) = serde_json::from_str(&json) {
                out.push(v);
            }
        }
    }
    for rec in latte_agent_core::pending_ask::load_for_session(&cwd, id)
        .into_iter().chain(latte_agent_core::pending_ask::load_for_session(&b.cwd, id))
    {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&rec.event_json) {
            if rec.wf_id.is_empty() && v["type"] == "PlanProposed" && v["plan_id"] == rec.choice_id
                && crate::tasks::recover_plan_import(b, id, &rec.choice_id)
            {
                continue;
            }
            if seen.insert(rec.choice_id) {
                out.push(v);
            }
        }
    }
    for record in latte_agent_core::delegate_recovery::pending(&cwd, id) {
        if seen.insert(record.choice_id()) {
            let event = record.event(&cwd);
            if let Ok(json) = latte_agent_core::event_json::chat_event_to_frontend_json(&event) {
                if let Ok(value) = serde_json::from_str(&json) {
                    out.push(value);
                }
            }
        }
    }
    for event in &mut out {
        if let Err(error) = latte_agent_core::code2book::refresh_pending_book(&b.cwd, event) {
            eprintln!("[book-plan] unable to refresh pending preview: {error}");
        }
    }
    Ok(out)
}

type TimeoutAnalysisKey = (std::path::PathBuf, String);
static TIMEOUT_ANALYSES: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashSet<TimeoutAnalysisKey>>> =
    std::sync::LazyLock::new(Default::default);

struct TimeoutAnalysisGuard(TimeoutAnalysisKey);

impl Drop for TimeoutAnalysisGuard {
    fn drop(&mut self) {
        TIMEOUT_ANALYSES.lock().remove(&self.0);
    }
}

async fn advise_on_timeout(
    backend: &UiBackend,
    cwd: &std::path::Path,
    record: &latte_agent_core::pending_ask::PendingAsk,
) -> Result<String, ApiError> {
    let timeout = record.timeout.as_ref().filter(|_| record.answer.is_none())
        .ok_or_else(|| ApiError::bad_request("此超时决定已经处理"))?;
    if let Some(analysis) = &timeout.analysis {
        return Ok(analysis.clone());
    }
    let key = (cwd.to_path_buf(), record.choice_id.clone());
    if !TIMEOUT_ANALYSES.lock().insert(key.clone()) {
        return Err(ApiError { status: 409, message: "Advisor 正在分析此超时".into() });
    }
    let _guard = TimeoutAnalysisGuard(key);
    let record = latte_agent_core::pending_ask::load(cwd, &record.choice_id)
        .filter(|record| record.answer.is_none())
        .ok_or_else(|| ApiError::bad_request("此超时决定已经处理"))?;
    if let Some(analysis) = record.timeout.as_ref().and_then(|timeout| timeout.analysis.clone()) {
        return Ok(analysis);
    }
    let checkpoint = load_checkpoint(cwd, &record.wf_id).map_err(ApiError::not_found)?;
    let request = if record.choice_id.starts_with("book-review-") {
        "分析大纲审阅为何暂停。区分回执格式冲突与证据缺口，根据检查点说明能否只续审、还需核实哪些内容。只提供分析和建议。"
    } else {
        "诊断这次工作流超时。指出日志能支持的触发原因、仍需核实的操作，以及何时可以安全续跑。只提供分析和建议，不执行操作。"
    };
    let digest = format!("检查点 {}\n工作流 {}\n{}", record.wf_id, checkpoint.workflow_name, record.question);
    let analysis = run_timeout_advisor(backend, cwd, request, &digest, "workflow_timeout_decision").await?;
    latte_agent_core::pending_ask::save_timeout_analysis(cwd, &record.choice_id, &analysis)
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::WouldBlock => ApiError { status: 409, message: error.to_string() },
            _ => ApiError::internal(error.to_string()),
        })?;
    Ok(analysis)
}

async fn run_timeout_advisor(
    backend: &UiBackend,
    cwd: &std::path::Path,
    request: &str,
    digest: &str,
    source: &str,
) -> Result<String, ApiError> {
    let config = Arc::new(backend.merged.read().clone());
    let engine = latte_agent_core::advisor_monitor::AdvisorReviewEngine::new(
        config, backend.resolver.clone(), GenerateParams::default(),
    ).with_watchdog_notes(cwd.to_path_buf(), false);
    let verdict = tokio::time::timeout(std::time::Duration::from_secs(45),
        engine.review(request, digest, source),
    ).await.map_err(|_| ApiError { status: 504, message: "Advisor 分析超时，超时决定仍待处理".into() })?
     .map_err(|error| ApiError::internal(format!("Advisor 分析失败：{error}")))?;
    Ok([verdict.reason, verdict.basis, verdict.hint].into_iter()
        .filter(|text| !text.trim().is_empty()).collect::<Vec<_>>().join("\n\n"))
}

async fn answer_delegate_recovery(
    b: &UiBackend,
    session_id: Option<&str>,
    choice_id: &str,
    question_id: Option<&str>,
    answer: &str,
) -> Result<ChoiceAnswerOutcome, ApiError> {
    use latte_agent_core::delegate_recovery::Lease;

    let id = session_id.ok_or_else(|| ApiError::bad_request("请提供委派所属会话"))?;
    if question_id.is_some() || !matches!(answer, "continue" | "abort" | "advisor") {
        return Err(ApiError::bad_request("未知委派恢复操作"));
    }
    let workspace_guard = b.session_fork_delete.read().await;
    let session = resolve_session(b, Some(id))?;
    let cwd = session.agent_cwd();
    let mut lease = Lease::acquire(&cwd, id, choice_id).map_err(|error| {
        use std::io::ErrorKind;
        match error.kind() {
            ErrorKind::WouldBlock => ApiError { status: 409, message: "该委派正在运行或正在收尾".into() },
            ErrorKind::NotFound => ApiError::not_found("委派恢复决定已失效或不属于此会话"),
            ErrorKind::InvalidInput => ApiError::bad_request("无效的委派恢复决定"),
            _ => ApiError::internal(error.to_string()),
        }
    })?;
    match answer {
        "advisor" => {
            let key = (cwd.clone(), choice_id.to_owned());
            if !TIMEOUT_ANALYSES.lock().insert(key.clone()) {
                return Err(ApiError { status: 409, message: "Advisor 正在分析此委派".into() });
            }
            let _guard = TimeoutAnalysisGuard(key);
            let record = lease.record.clone();
            drop(lease);
            drop(workspace_guard);
            use latte_agent_core::trace::TraceEvent;
            let trace = b.subsession_store.read_persisted_last_n(&record.sub_id, 16, 8192)
                .map(|(events, _)| events.into_iter().map(|event| match event {
                    TraceEvent::ModelCallFailed { error_kind, latency_ms, .. } =>
                        format!("模型请求失败（{}，{latency_ms}ms）", error_kind.label()),
                    TraceEvent::ModelCallSlow { elapsed_secs, .. } =>
                        format!("模型请求已运行 {elapsed_secs}s"),
                    TraceEvent::ToolExec { name, latency_ms, .. } =>
                        format!("工具 {name} 调用结束（{latency_ms}ms）"),
                    other => other.variant_name().into(),
                }).collect::<Vec<_>>().join("\n")).unwrap_or_default();
            let digest = format!(
                "子会话 {}\n角色 {}\n任务 {}\n中断情况 {}\n最近的事件\n{}",
                record.sub_id, record.role_id, record.task.chars().take(2000).collect::<String>(),
                record.reason(), trace
            );
            let request = "分析这次委派中断。依据给出的情况解释能确认的原因、还需核查的线索和继续的影响。不要声称已查看未提供的日志。";
            run_timeout_advisor(b, &cwd, request, &digest, "delegate_timeout_decision")
                .await.map(ChoiceAnswerOutcome::TimeoutAnalysis)
        }
        "abort" => {
            let record = lease.record.clone();
            lease.close().map_err(|error| ApiError::internal(error.to_string()))?;
            let controller = session.controller_or_spawn().await.ok();
            if let Some(controller) = controller {
                let events = controller.event_sender();
                let _ = events.send(ChatEvent::ChoiceCancelled { choice_id: choice_id.into() });
                if record.result().is_none() {
                    let _ = events.send(ChatEvent::DelegateFinished {
                        from_role: "manager".into(), to_role: record.role_id, sub_id: record.sub_id,
                        status: "cancelled".into(), summary: "用户中止了委派续跑".into(), wf_id: None,
                    });
                }
            }
            Ok(ChoiceAnswerOutcome::DeliveredLive)
        }
        _ => {
            let controller = session.controller_or_spawn().await
                .map_err(|error| ApiError::internal(format!("启动会话控制器失败：{error}")))?;
            let (merged, advisor_gate) = b.workflow_cfg_snapshot();
            controller.resume_delegate(lease, &merged, advisor_gate).await
                .map_err(|message| ApiError { status: 409, message })?;
            let _ = controller.event_sender().send(ChatEvent::ChoiceCancelled { choice_id: choice_id.into() });
            Ok(ChoiceAnswerOutcome::DeliveredViaResume)
        }
    }
}

/// [`deliver_choice_answer`] 的结果。
pub enum ChoiceAnswerOutcome {
    /// 直达活着的等待方。
    DeliveredLive,
    /// 多题弹框：这一题收下了，还在等其余题。等待方尚未被唤醒。
    PartiallyCollected,
    TimeoutAnalysis(String),
    TimeoutWritesVerified(usize),
    TimeoutCommandConfirmed,
    /// 答案已落进 checkpoint 并触发断点续跑。
    DeliveredViaResume,
    /// 没有等待方也没有可恢复的落盘记录 → 前端降级成普通消息。
    NotFound,
    /// 记录有效但续跑起不来（workflow 定义没了等）。
    ResumeFailed(ApiError),
}

/// 投递一个阻塞 ask 的答案。
///
/// 两条路：
/// 1. **等待方还活着**（同进程）：`choice::resolve` 直接把答案交给挂起
///    的工具调用，子代理拿着答案继续干活。
/// 2. **孤儿**（服务器重启过，等待方随进程消失）：把答案补写成该 run
///    checkpoint 里的一条 `Answer` 行，然后从断点续跑。续跑的 run 跳过
///    已完成的 step，走到同一个 `ask` 时 `AnswerLog::recall` 命中，
///    不再弹框，整个 workflow 继续往下走。
///
/// 两条都不通才算未送达（未知 id / checkpoint 已清），由调用方回 404
/// 让前端降级成普通消息。
pub async fn deliver_choice_answer(
    b: &UiBackend,
    choice_id: &str,
    answer: String,
) -> ChoiceAnswerOutcome {
    deliver_choice_answer_for(b, choice_id, None, answer).await
}

/// [`deliver_choice_answer`] 的多题版：`question_id` 为 `Some` 时只投递
/// 这**一道题**的答案，收齐全部题目才唤醒等待方。
///
/// 单题形态（`question_id = None`，或挂起项没有记 `expected`）行为与
/// [`deliver_choice_answer`] 完全一致 —— 旧前端、旧落盘记录、CLI 都走
/// 这条，不受影响。
pub async fn deliver_choice_answer_for(
    b: &UiBackend,
    choice_id: &str,
    question_id: Option<&str>,
    answer: String,
) -> ChoiceAnswerOutcome {
    deliver_session_choice_answer(b, None, choice_id, question_id, answer).await
}

/// Legacy clients send only a role-local ID. Determine ownership before
/// mutating a prompt, accepting an answer, or writing to the task board.
/// Unbound manual imports remain valid but cannot approve any session.
pub(crate) fn prompt_owner(
    b: &UiBackend, id: &str, requested: Option<&str>,
) -> Result<Option<String>, ApiError> {
    use latte_agent_core::{choice, controller::PlanStage, pending_ask};
    let owns = |session: &SessionHandle| {
        let sid = &session.session_id;
        let live = session.try_controller().is_some_and(|controller| {
            choice::has_dialog_for_channel(id, &controller.event_sender())
                || matches!(controller.plan_stage(), PlanStage::PendingApproval { plan_id } if plan_id == id)
        });
        if live {
            return true;
        }
        let on_disk = |cwd: &std::path::Path| {
            pending_ask::has_session_prompt(cwd, id, sid)
                || pending_ask::load(cwd, id).is_some_and(|rec| rec.choice_id == id && rec.session_id == *sid)
        };
        let cwd = session.agent_cwd();
        on_disk(&cwd) || (cwd != b.cwd && on_disk(&b.cwd))
    };

    // Normal UI traffic targets one session. Never hold the session map
    // lock during a disk lookup, including on the legacy fallback path.
    if let Some(sid) = requested {
        let session = b.sessions.read().get(sid).cloned();
        if session.as_deref().is_some_and(owns) {
            return Ok(Some(sid.into()));
        }
    }
    let sessions: Vec<_> = b.sessions.read().values().cloned().collect();
    let mut owner = None;
    for session in sessions {
        if requested == Some(session.session_id.as_str()) || !owns(&session) {
            continue;
        }
        if requested.is_some() {
            return Err(ApiError { status: 409, message: "该待办不属于当前会话".into() });
        }
        if owner.is_some() {
            return Err(ApiError { status: 409, message: "多个会话有同编号待办，请指定 session_id".into() });
        }
        owner = Some(session.session_id.clone());
    }
    Ok(owner)
}

pub async fn deliver_session_choice_answer(
    b: &UiBackend,
    session_id: Option<&str>,
    choice_id: &str,
    question_id: Option<&str>,
    answer: String,
) -> ChoiceAnswerOutcome {
    if choice_id.starts_with(latte_agent_core::delegate_recovery::CHOICE_PREFIX) {
        return answer_delegate_recovery(b, session_id, choice_id, question_id, &answer)
            .await.unwrap_or_else(ChoiceAnswerOutcome::ResumeFailed);
    }
    use latte_agent_core::choice::{self, AnswerScope};
    let owner = match prompt_owner(b, choice_id, session_id) {
        Ok(Some(id)) => id,
        Ok(None) => return ChoiceAnswerOutcome::NotFound,
        Err(error) => return ChoiceAnswerOutcome::ResumeFailed(error),
    };
    let session = match resolve_session(b, Some(&owner)) {
        Ok(session) => session,
        Err(error) => return ChoiceAnswerOutcome::ResumeFailed(error),
    };
    let session_cwd = session.agent_cwd();
    let scope = AnswerScope::Session(session.try_controller().map(|c| c.event_sender()));
    if scope.conflicts_with_waiter(choice_id) {
        return ChoiceAnswerOutcome::ResumeFailed(ApiError {
            status: 409, message: "该提问不属于当前会话".into(),
        });
    }
    // Multi-question prompts remain available until all answers arrive.
    if question_id.is_none() {
        choice::dismiss_prompt_in(&scope, choice_id);
    }
    let persisted = [&session_cwd, &b.cwd].into_iter().find_map(|cwd| {
        latte_agent_core::pending_ask::load(cwd, choice_id)
            .filter(|record| !record.wf_id.is_empty() && record.choice_id == choice_id && record.session_id == owner)
            .map(|record| (cwd, record))
    });
    if let Some((cwd, record)) = persisted {
        let is_timeout = record.timeout.is_some();
        if is_timeout && record.answer.as_deref().is_some_and(|saved| saved != answer) {
            return ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 409, message: "此超时决定已提交".into() });
        }
        if record.recovery_done {
            return ChoiceAnswerOutcome::DeliveredLive;
        }
        if is_timeout && answer == "advisor" && question_id.is_none() {
            return match advise_on_timeout(b, cwd, &record).await {
                Ok(text) => ChoiceAnswerOutcome::TimeoutAnalysis(text),
                Err(error) => ChoiceAnswerOutcome::ResumeFailed(error),
            };
        }
        if is_timeout && record.answer.is_none() && matches!(answer.as_str(), "continue" | "verify_write" | "confirm_command") {
            let busy = || {
                resolve_session(b, Some(&record.session_id)).ok()
                    .and_then(|session| session.try_controller())
                    .is_some_and(|controller| controller.has_active_workflow())
                    || b.session_workflows.read().contains_key(&record.session_id)
            };
            // A persisted decision can become visible just before the previous
            // run drops its lease. Do not accept the answer while it is active.
            if answer == "continue"
                && (is_timeout || choice_id.starts_with("book-review-"))
            {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
                while busy() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }
            if busy() {
                return ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 409, message: "工作流正在收尾，请重试".into() });
            }
        }
        match load_checkpoint(cwd, &record.wf_id) {
            Ok(state) if !is_timeout && record.answer.is_none() && state.has_answer(&record.question) => {
                return ChoiceAnswerOutcome::DeliveredLive;
            }
            Ok(_) => {}
            Err(error) => return ChoiceAnswerOutcome::ResumeFailed(ApiError::not_found(error)),
        }
        if is_timeout && answer == "confirm_command" && question_id.is_none() {
            if session_id != Some(record.session_id.as_str()) {
                return ChoiceAnswerOutcome::ResumeFailed(ApiError::bad_request("请提供超时决定所属的会话"));
            }
            return match latte_agent_core::pending_ask::confirm_timeout_command(cwd, choice_id) {
                Ok(()) => ChoiceAnswerOutcome::TimeoutCommandConfirmed,
                Err(error) => ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 409, message: error.to_string() }),
            };
        }
        if is_timeout && answer == "verify_write" && question_id.is_none() {
            if session_id != Some(record.session_id.as_str()) {
                return ChoiceAnswerOutcome::ResumeFailed(ApiError::bad_request("请提供超时决定所属的会话"));
            }
            return match latte_agent_core::pending_ask::verify_timeout_writes(cwd, choice_id) {
                Ok(count) => ChoiceAnswerOutcome::TimeoutWritesVerified(count),
                Err(error) => ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 409, message: error.to_string() }),
            };
        }
        let record = match latte_agent_core::pending_ask::accept_answer(cwd, choice_id, question_id, &answer) {
            Ok(Some(record)) => record,
            Ok(None) => return ChoiceAnswerOutcome::NotFound,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                return ChoiceAnswerOutcome::ResumeFailed(ApiError::bad_request(error.to_string()));
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                return ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 409, message: error.to_string() });
            }
            Err(error) => return ChoiceAnswerOutcome::ResumeFailed(ApiError::internal(error.to_string())),
        };
        if is_timeout && record.answer.as_deref().is_some_and(|saved| saved != answer) {
            return ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 409, message: "此超时决定已提交".into() });
        }
        if record.recovery_done {
            return ChoiceAnswerOutcome::DeliveredLive;
        }
        let Some(answer) = record.answer else {
            return ChoiceAnswerOutcome::PartiallyCollected;
        };
        if choice::resolve_in(&scope, choice_id, answer) {
            return ChoiceAnswerOutcome::DeliveredLive;
        }
        return match spawn_workflow_resume_for_choice(
            b, &record.session_id, Some(record.wf_id), None, Some(choice_id),
        ).await {
            Ok(_) => ChoiceAnswerOutcome::DeliveredViaResume,
            Err(error) if error.status == 409 && !is_timeout => ChoiceAnswerOutcome::DeliveredViaResume,
            Err(error) => ChoiceAnswerOutcome::ResumeFailed(error),
        };
    }
    if let Some(qid) = question_id {
        match choice::resolve_one_in(&scope, choice_id, qid, answer.clone()) {
            Ok(true) => {
                choice::dismiss_prompt_in(&scope, choice_id);
                return ChoiceAnswerOutcome::DeliveredLive;
            }
            Ok(false) => return ChoiceAnswerOutcome::PartiallyCollected,
            // 未知 id / 未知题号：落到下面的孤儿续跑路径去判。
            Err(()) => {}
        }
    } else if choice::resolve_in(&scope, choice_id, answer.clone()) {
        return ChoiceAnswerOutcome::DeliveredLive;
    }
    ChoiceAnswerOutcome::NotFound
}

pub(crate) fn dismiss_session_prompt(b: &UiBackend, session_id: &str, prompt_id: &str) -> bool {
    let Ok(session) = resolve_session(b, Some(session_id)) else { return false };
    let scope = latte_agent_core::choice::AnswerScope::Session(
        session.try_controller().map(|controller| controller.event_sender()),
    );
    let hit = latte_agent_core::choice::dismiss_prompt_in(&scope, prompt_id);
    let cwd = session.agent_cwd();
    latte_agent_core::pending_ask::remove_session_prompt(&cwd, prompt_id, session_id);
    if cwd != b.cwd {
        latte_agent_core::pending_ask::remove_session_prompt(&b.cwd, prompt_id, session_id);
    }
    hit
}

/// 用户已处理某个非阻塞弹框（提交选择 / 跳过 / 关掉不再需要）→ 从
/// 补发表里销账。返回是否命中（幂等：未命中不算错误，可能是阻塞
/// ask 走的 `choice-answer`，或已被别的 tab 处理过）。
///
/// 内存表 + 落盘**两处都销账**：重启后 `PROMPTS` 是空的，用户处理的
/// 正是从盘上补发出来的那条 —— 只清内存会让它下次刷新又冒出来。
pub fn dismiss_prompt(b: &UiBackend, prompt_id: &str) -> bool {
    prompt_owner(b, prompt_id, None).ok().flatten()
        .is_some_and(|sid| dismiss_session_prompt(b, &sid, prompt_id))
}

/// 拿 session controller 的事件 broadcast **sender**（懒 spawn 同
/// [`subscribe_session`]）。任务看板把绑定 workflow 的 run 直接跑在
/// session 的事件流上：`run_workflow` 的 WorkflowStarted/Step/Turn/
/// Finished 经它进入该 session 的 SSE 与 event_log 归档。
pub async fn session_event_sender(
    b: &UiBackend,
    id: &str,
) -> Result<broadcast::Sender<ChatEvent>, ApiError> {
    let h = resolve_session(b, Some(id))?;
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    Ok(controller.event_sender())
}

/// 把用户诉求写进 session controller 的 `last_user_input`（不发消息）。
/// 任务看板派发绑定 workflow 的任务时直接在 session 事件流上跑
/// workflow、不走 `submit_input`，不补这一笔 advisor 审查看到的
/// 「用户当前问题」就是空串，无法判断分派是否合理。
pub async fn session_record_user_input(
    b: &UiBackend,
    id: &str,
    text: &str,
) -> Result<(), ApiError> {
    let h = resolve_session(b, Some(id))?;
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    ensure_session_persisted(&h).await?;
    controller.record_user_input(text);
    Ok(())
}

/// 拿 session controller 的 session-level 暂停门（`Arc<AgentPauseGate>`）。
/// 任务看板把绑定 workflow 的 run 也用**同一个** gate —— 用户 ⏸ 时
/// 看板派的 workflow 也一起停；▶ 一起恢复。
pub async fn session_pause_gate(
    b: &UiBackend,
    id: &str,
) -> Result<Arc<latte_agent_core::pause_gate::AgentPauseGate>, ApiError> {
    let h = resolve_session(b, Some(id))?;
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    Ok(controller.session_pause_gate())
}

/// 拿 session controller 的 per-turn 取消旗标（`Arc<AtomicBool>`）。
/// 任务看板派发/续跑的 workflow run 挂上它，用户点「终止当前任务」
/// （`POST /api/chat/cancel-turn`）就能掐掉卡住的 step 而不炸掉整个
/// session。workflow step 已无 wall-clock 硬超时，这是唯一的
/// per-turn 逃生口——传 `None` 的话只剩 session cancel_flag 全杀。
pub async fn session_turn_cancel_flag(
    b: &UiBackend,
    id: &str,
) -> Result<Arc<std::sync::atomic::AtomicBool>, ApiError> {
    let h = resolve_session(b, Some(id))?;
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    Ok(controller.session_turn_cancel_flag())
}

/// 拿 session controller 的 advisor intervene 暂停门
/// （`AdvisorPauseGate`）。任务看板/续跑的 workflow 分派共用同一个
/// gate——advisor 判 Intervene「等待用户拍板」时，workflow 流水线
/// 也一起 park（此前只对 watched role 的主 runner 生效）。
pub async fn session_advisor_pause_gate(
    b: &UiBackend,
    id: &str,
) -> Result<latte_agent_core::advisor_monitor::AdvisorPauseGate, ApiError> {
    let h = resolve_session(b, Some(id))?;
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    Ok(controller.advisor_pause_gate())
}
// ─── Roles ────────────────────────────────────────────────────────

pub fn list_roles(b: &UiBackend) -> Vec<RoleInfo> {
    build_role_info(&b.merged.read())
}

pub fn build_role_info(cfg: &AgentConfig) -> Vec<RoleInfo> {
    let mut out = Vec::with_capacity(cfg.roles.len());
    let mut ids: Vec<&String> = cfg.roles.keys().collect();
    ids.sort();
    for id in ids {
        if let Some(tpl) = cfg.roles.get(id) {
            out.push(RoleInfo {
                id: id.clone(),
                name: tpl.name.clone(),
                icon: tpl.icon.clone(),
            });
        }
    }
    out
}

// ─── Role Config API（角色编辑器） ────────────────────────────────

/// `GET /api/roles/config` 返回的单个角色条目。
#[derive(Serialize)]
pub struct RoleConfigEntry {
    pub id: String,
    pub name: String,
    pub category: String,
    pub icon: String,
    pub model_tier: String,
    pub model_chain: Vec<String>,
    pub temperature: Option<f64>,
    pub tools: Vec<String>,
    pub skills: Vec<String>,
    /// 领域代码/文档路径（注入角色系统提示，见 core `RoleTemplate::code_paths`）。
    pub code_paths: Vec<String>,
    /// 一句话职责介绍（见 core `RoleTemplate::description`）——delegate
    /// 工具的角色花名册按它展示；角色编辑器可编辑。
    pub description: String,
    pub prompt_file: Option<String>,
    pub prompt_path: Option<String>,
    pub config_path: String,
    pub prompt: String,
}

/// `GET /api/roles/config` 同时返回的可用模型清单，给角色编辑器的
/// 「模型链」下拉框使用 —— 避免用户手敲 model id（容易打错或记错）。
///
/// 数据源：合并后的 `cfg.models.models`（已经走过项目 + 全局两层合并，
/// 与 `GET /api/models` 同源）。`source` 字段供 UI 在 option 标签里
/// 显示「项目 / 全局 / catalog」标签，让用户知道这条记录是否在磁盘上。
#[derive(Serialize, Clone, Debug)]
pub struct AvailableModel {
    /// 模型 id（同时是 API 请求里的 `model` 字段，也是 `model_chain`
    /// 里实际写入的字符串）。注意：后端 `ModelDef.name` 的别名是
    /// `model_name`，与此刻的 `name` 字段语义一致。
    pub name: String,
    /// 厂商标识，与 `name` 一起组成 `provider/name` 全键。
    pub provider: String,
    /// "project" / "global" / "catalog"：UI 显示用标签。
    pub source: String,
    /// 复合键 `provider/name`。同名多条（项目层 + 全局层各一个文件）
    /// 时 UI 靠 `key + source` 区分选项；写入 `model_chain` 的仍是
    /// `name`（协议限制：model_chain 只存 model id）。
    pub key: String,
}

#[derive(Serialize)]
pub struct RolesConfigResponse {
    pub roles: Vec<RoleConfigEntry>,
    pub available_tools: Vec<String>,
    /// 合并后的可用模型清单（按 provider 排序后按 name 排序），供
    /// 角色编辑器的「模型链」下拉框使用。
    pub available_models: Vec<AvailableModel>,
    pub tiers: Vec<String>,
    pub workspace_path: String,
    pub agents_config_path: String,
    pub sessions_path: String,
}

/// 全局配置根目录（`$LATTE_HOME` 或 `~/.latte`）。None = 无 HOME。
fn global_root_dir() -> Option<PathBuf> {
    latte_agent_core::global_config::GlobalConfig::global_dir()
}

/// 全局 agents.d 目录。
fn global_agents_dir() -> PathBuf {
    ConfigLayer::Global
        .agents_dir()
        .unwrap_or_else(|| global_root_dir().unwrap_or_default().join("agents.d"))
}

/// 文件存在且包含 `[roles.<role_id>]` 表（`roles = {}` 之类的空壳不算）。
fn role_file_has_section(path: &std::path::Path, role_id: &str) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|content| content.parse::<toml_edit::DocumentMut>().ok())
        .map(|doc| {
            doc.get("roles")
                .and_then(|r| r.get(role_id))
                .and_then(|r| r.as_table())
                .is_some()
        })
        .unwrap_or(false)
}

/// 角色 TOML 的有效路径（显示 / 读取 / 写入共用，保证三处一致）：
/// 1. 项目 agents 目录下的文件含 `[roles.<id>]` 节 → 项目路径；
/// 2. 否则 → 全局 `agents.d/<id>.toml`（文件可能尚不存在，此时即保存目标，
///    写入时创建）。
/// 返回 `(路径, 是否项目层)`。
fn resolve_role_toml_path(
    project_agents_dir: &std::path::Path,
    global_agents_dir: &std::path::Path,
    role_id: &str,
) -> (PathBuf, bool) {
    let project_path = project_agents_dir.join(format!("{role_id}.toml"));
    if role_file_has_section(&project_path, role_id) {
        return (project_path, true);
    }
    (global_agents_dir.join(format!("{role_id}.toml")), false)
}

/// 角色 prompt 的有效路径，镜像 runtime `RoleTemplate::resolve` 的读取顺序：
/// 1. `<cwd>/<prompt_file>` 存在 → 项目 prompt；
/// 2. `<global_root>/prompts.d/<basename>` 存在 → 全局覆盖；
/// 3. 都不存在 → 保存目标：项目角色走路径 1，全局角色走路径 2。
/// 绝对路径 / `~` 前缀 / 含 `..` 的路径不做全局回退（与 runtime 一致），
/// 直接按字面路径使用。
fn resolve_prompt_path(
    cwd: &std::path::Path,
    global_root: Option<&std::path::Path>,
    prompt_file: &str,
    project_role: bool,
) -> PathBuf {
    let direct = cwd.join(prompt_file);
    let skip_global =
        prompt_file.starts_with('/') || prompt_file.starts_with('~') || prompt_file.contains("..");
    if skip_global {
        return direct;
    }
    if direct.is_file() {
        return direct;
    }
    let global = global_root.and_then(|root| {
        std::path::Path::new(prompt_file)
            .file_name()
            .map(|b| root.join("prompts.d").join(b))
    });
    if let Some(g) = &global {
        if g.is_file() {
            return g.clone();
        }
    }
    match (project_role, global) {
        (true, _) => direct,
        (false, Some(g)) => g,
        (false, None) => direct,
    }
}

/// 读取角色当前 prompt，镜像 runtime 的解析顺序：`cwd.join(prompt_file)`
/// → 全局 `prompts.d/<basename>` → 内嵌兜底 prompt → 空串。
fn read_role_prompt(
    cwd: &std::path::Path,
    global_root: Option<&std::path::Path>,
    tpl: &latte_agent_core::role::RoleTemplate,
) -> String {
    if let Some(file) = &tpl.prompt_file {
        let skip_global = file.starts_with('/') || file.starts_with('~') || file.contains("..");
        if let Ok(content) = std::fs::read_to_string(cwd.join(file)) {
            return content;
        }
        if !skip_global {
            if let Some(basename) = std::path::Path::new(file).file_name() {
                if let Some(root) = global_root {
                    if let Ok(content) =
                        std::fs::read_to_string(root.join("prompts.d").join(basename))
                    {
                        return content;
                    }
                }
            }
        }
    }
    latte_agent_core::prompts::for_role(&tpl.id)
        .map(str::to_string)
        .unwrap_or_default()
}

fn role_config_entry(b: &UiBackend, tpl: &latte_agent_core::role::RoleTemplate) -> RoleConfigEntry {
    let project_dir = agents_config_dir(&b.cwd, &b.agents_config);
    let (toml_path, project_role) =
        resolve_role_toml_path(&project_dir, &global_agents_dir(), &tpl.id);
    let global_root = global_root_dir();
    let prompt_path = tpl.prompt_file.as_ref().map(|file| {
        resolve_prompt_path(&b.cwd, global_root.as_deref(), file, project_role)
            .display()
            .to_string()
    });
    RoleConfigEntry {
        id: tpl.id.clone(),
        name: tpl.name.clone(),
        category: tpl.category.clone(),
        icon: tpl.icon.clone(),
        model_tier: tpl.model_tier.clone(),
        model_chain: tpl.model_chain.clone(),
        temperature: tpl.temperature,
        tools: tpl.tools.clone(),
        skills: tpl.skills.clone(),
        code_paths: tpl.code_paths.clone(),
        description: tpl.description.clone(),
        prompt_file: tpl.prompt_file.clone(),
        prompt_path,
        config_path: toml_path.display().to_string(),
        prompt: read_role_prompt(&b.cwd, global_root.as_deref(), tpl),
    }
}

/// 枚举全部可用工具的 short name：注册全部 builtin packages 后取
/// `get_tool_names()` 的最后一段，再补上 `code_graph`（core 单独 register）、
/// controller 运行时注册的动态工具（`DYNAMIC_TOOL_CATALOG`）与配置层别名
/// （`TOOL_ALIAS_GROUPS`，`agents.toml` 里可以直接写 `tools = ["mcp"]`），
/// 去重排序。
///
/// 与工具面板的 `crate::tools::enumerate_inner()` 共用同一批 core 常量，
/// 避免两处各维护一份手抄清单后漂移（历史上角色编辑器补了 `code_graph`、
/// 工具面板没补，doc_* 四个工具两边都漏）。
async fn enumerate_available_tools() -> Result<Vec<String>, ApiError> {
    use latte_rs_agent_tools::prelude::*;
    let mgr = create_tool_manager();
    for p in builtin_tool_packages() {
        mgr.register_package(p)
            .await
            .map_err(|e| ApiError::internal(format!("register_package: {e}")))?;
    }
    let mut names: std::collections::BTreeSet<String> = mgr
        .get_tool_names()
        .into_iter()
        .map(|n| n.rsplit('.').next().unwrap_or(&n).to_string())
        .collect();
    names.insert(latte_agent_core::controller::code_graph_tool().name);
    names.extend(
        latte_agent_core::controller::DYNAMIC_TOOL_CATALOG
            .iter()
            .map(|(id, _)| (*id).to_string()),
    );
    names.extend(
        latte_agent_core::controller::TOOL_ALIAS_GROUPS
            .iter()
            .map(|(alias, _)| (*alias).to_string()),
    );
    Ok(names.into_iter().collect())
}

///
/// 背景：merged 只在 server 启动时加载一次，而角色 TOML 可能被外部
/// 编辑器改动——角色编辑器「表单编辑」读内存、「源文件编辑」读磁盘，
/// 两边会不一致。每次 `GET /api/roles/config` 前调用本函数，让表单
/// 始终反映磁盘上的有效配置（之后新 session 也直接用新配置）。
///
/// 分层语义与 core `load_with_global` / `merge_global_into` 一致：
/// 项目层优先；全局层只贡献项目未声明的 id，并为已声明的角色补空字段
/// （`model_chain` / `icon` / `temperature`）。磁盘两层都没有任何角色
/// 时保持内存现状（嵌入式/测试注入的纯内存配置不被清空）。
fn reload_roles_from_disk(b: &UiBackend) {
    reload_roles_from_disk_with(b, &global_agents_dir());
}

fn reload_roles_from_disk_with(b: &UiBackend, global_dir: &Path) {
    use latte_agent_core::role::RoleTemplate;
    let mut roles: std::collections::HashMap<String, RoleTemplate> = Default::default();
    // 项目层：agents_config 原值（相对 b.cwd 解析），文件或目录模式均可。
    let raw = PathBuf::from(&b.agents_config);
    let abs = if raw.is_absolute() {
        raw
    } else {
        b.cwd.join(raw)
    };
    if std::fs::metadata(&abs).is_ok() {
        if let Some(p) = abs.to_str() {
            if let Ok(part) = AgentConfig::load(p) {
                roles.extend(part.roles);
            }
        }
    }
    // 全局层：项目未声明的 id 直接插入；已声明的只补空字段。
    if global_dir.is_dir() {
        if let Some(g) = global_dir.to_str().and_then(|p| AgentConfig::load(p).ok()) {
            for (id, role) in g.roles {
                match roles.entry(id) {
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(role);
                    }
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        let existing = e.get_mut();
                        if existing.model_chain.is_empty() && !role.model_chain.is_empty() {
                            existing.model_chain = role.model_chain;
                        }
                        if existing.icon.is_empty() && !role.icon.is_empty() {
                            existing.icon = role.icon;
                        }
                        if existing.temperature.is_none() && role.temperature.is_some() {
                            existing.temperature = role.temperature;
                        }
                    }
                }
            }
        }
    }
    if roles.is_empty() {
        return;
    }
    b.merged.write().roles = roles;
    // 磁盘上的角色编辑（外部改文件）同样触发热替换，运行中的
    // session / workflow 分派用上新模型指派。
    hot_reload_resolver(b);
}

pub async fn get_roles_config(b: &UiBackend) -> Result<RolesConfigResponse, ApiError> {
    // 表单数据与源文件 tab 同源：先从磁盘重载，再读内存。
    reload_roles_from_disk(b);
    let agents_dir = agents_config_dir(&b.cwd, &b.agents_config);
    let (roles, available_models) = {
        let cfg = b.merged.read();
        let mut ids: Vec<&String> = cfg.roles.keys().collect();
        ids.sort();
        let roles: Vec<RoleConfigEntry> = ids
            .into_iter()
            .filter_map(|id| cfg.roles.get(id))
            .map(|tpl| role_config_entry(b, tpl))
            .collect();
        let available_models = enumerate_available_models(b);
        (roles, available_models)
    };
    let available_tools = enumerate_available_tools().await?;
    Ok(RolesConfigResponse {
        roles,
        available_models,
        available_tools,
        tiers: vec!["premium".into(), "standard".into(), "budget".into()],
        workspace_path: b.cwd.display().to_string(),
        agents_config_path: agents_dir.display().to_string(),
        sessions_path: crate::sessions::SessionPersist::dir_for(&b.cwd)
            .display()
            .to_string(),
    })
}

/// 枚举可用模型 —— 给角色编辑器的「模型链」下拉框使用。
///
/// 数据源与 [`list_models`] **完全同源**：磁盘扫描的 `ModelsState::entries`
/// （不去重，每个 model 文件一条记录）+ 内存 catalog 里未落盘的补充。
/// 这样角色编辑器看到的模型集合与模型管理面板一致 —— 同一
/// `provider/name` 在项目层与全局层各有一个文件时，两边都列出两条，
/// 且都带各自的 source 标签。
///
/// 排序：provider → name → source → 无 path，保证 UI 下拉框顺序稳定。
fn enumerate_available_models(b: &UiBackend) -> Vec<AvailableModel> {
    let cfg = b.merged.read();
    let project_dir = b.cwd.join(".latte/models.d");
    let on_disk =
        crate::models::ModelsState::load(&project_dir, &global_dir_fallback()).unwrap_or_default();
    let mut out: Vec<AvailableModel> = Vec::new();
    let mut seen_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (key, recs) in &on_disk.entries {
        for (src, _path, def) in recs {
            out.push(AvailableModel {
                name: def.name.clone(),
                provider: def.provider.clone(),
                source: source_label(*src).to_string(),
                key: key.clone(),
            });
            seen_keys.insert(key.clone());
        }
    }
    // 内存 catalog 里有但磁盘上不存在的（catalog 源）追加在末尾。
    for def in &cfg.models.models {
        let key = if def.name.contains('/') {
            def.name.clone()
        } else {
            format!("{}/{}", def.provider, def.name)
        };
        if seen_keys.contains(&key) {
            continue;
        }
        out.push(AvailableModel {
            name: def.name.clone(),
            provider: def.provider.clone(),
            source: "catalog".to_string(),
            key: key.clone(),
        });
    }
    out.sort_by(|a, b| {
        a.provider
            .cmp(&b.provider)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.source.cmp(&b.source))
    });
    out
}

/// `POST /api/roles/config` 的请求体；Tauri `ui_roles_config_save` 的
/// `config` 参数也是它。`category` / `prompt_file` / `skills` 不在
/// 其中 —— 保存时保持原值不变。
#[derive(Deserialize)]
pub struct SaveRoleConfigRequest {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub model_tier: String,
    #[serde(default)]
    pub model_chain: Vec<String>,
    pub temperature: Option<f64>,
    #[serde(default)]
    pub tools: Vec<String>,
    /// 领域代码/文档路径（空数组 = 清空）。
    #[serde(default)]
    pub code_paths: Vec<String>,
    /// 一句话职责介绍。`None` = 不改动（前端没传时保留磁盘原值），
    /// `Some("")` = 清空。
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub prompt: String,
}
fn agents_config_dir(cwd: &std::path::Path, agents_config: &str) -> PathBuf {
    let raw = PathBuf::from(agents_config);
    let p = if raw.is_absolute() {
        raw
    } else {
        cwd.join(raw)
    };
    if p.is_file() {
        return p
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| cwd.join(".latte/agents.d"));
    }
    if agents_config.trim().is_empty() {
        return cwd.join(".latte/agents.d");
    }
    p
}

fn str_array(items: &[String]) -> toml_edit::Array {
    items.iter().map(String::as_str).collect()
}

/// 重写 `.latte/agents.d/<id>.toml`。已有文件用 toml_edit 原地改值，
/// 保持原有字段顺序/格式；新文件按项目现有风格（参考 manager.toml）
/// 排字段顺序。`category` / `prompt_file` / `skills` 保持原值。
fn write_role_toml(
    path: &std::path::Path,
    tpl: &latte_agent_core::role::RoleTemplate,
    req: &SaveRoleConfigRequest,
) -> Result<(), String> {
    use toml_edit::{value, DocumentMut, Item, Table};
    let content = std::fs::read_to_string(path).ok();
    let mut doc: DocumentMut = match &content {
        Some(c) => c
            .parse()
            .map_err(|e| format!("parse {}: {e}", path.display()))?,
        None => DocumentMut::new(),
    };
    let role_exists = doc
        .get("roles")
        .and_then(|r| r.get(req.id.as_str()))
        .and_then(|r| r.as_table())
        .is_some();

    // 如果 roles 存在但 role_exists 为 false（如 `roles = {}` inline table），
    // toml_edit 无法向 inline table 追加 key，需要重建 roles 表。
    let roles_is_inline = doc.get("roles").map_or(false, |r| !r.is_table());

    if role_exists && !roles_is_inline {
        let t = doc["roles"][req.id.as_str()].as_table_mut().unwrap();
        t["name"] = value(req.name.clone());
        t["icon"] = value(req.icon.clone());
        t["model_tier"] = value(req.model_tier.clone());
        t["model_chain"] = value(str_array(&req.model_chain));
        t["tools"] = value(str_array(&req.tools));
        t["code_paths"] = value(str_array(&req.code_paths));
        // description 只在请求显式携带时改写；前端没传（None）保留磁盘原值。
        if let Some(desc) = &req.description {
            t["description"] = value(desc.clone());
        }
        match req.temperature {
            Some(temp) => {
                t["temperature"] = value(temp);
            }
            None => {
                t.remove("temperature");
            }
        }
    } else {
        // toml_edit 无法覆盖已有的 inline table key（如 `roles = {}`），
        // 需要先删除再重建。
        doc.remove("roles");
        let mut roles = Table::new();
        let mut t = Table::new();
        t["id"] = value(req.id.clone());
        t["name"] = value(req.name.clone());
        t["category"] = value(tpl.category.clone());
        t["model_tier"] = value(req.model_tier.clone());
        if let Some(pf) = &tpl.prompt_file {
            t["prompt_file"] = value(pf.clone());
        }
        if let Some(temp) = req.temperature {
            t["temperature"] = value(temp);
        }
        if !req.model_chain.is_empty() {
            t["model_chain"] = value(str_array(&req.model_chain));
        }
        t["icon"] = value(req.icon.clone());
        t["tools"] = value(str_array(&req.tools));
        if !req.code_paths.is_empty() {
            t["code_paths"] = value(str_array(&req.code_paths));
        }
        if let Some(desc) = req.description.as_ref().filter(|d| !d.is_empty()) {
            t["description"] = value(desc.clone());
        }
        if !tpl.skills.is_empty() {
            t["skills"] = value(str_array(&tpl.skills));
        }
        roles[req.id.as_str()] = Item::Table(t);
        doc["roles"] = Item::Table(roles);
    }
    let output = doc.to_string();
    std::fs::write(path, &output).map_err(|e| format!("write {}: {e}", path.display()))
}

/// 保存角色配置：重写角色 TOML → 写 prompt 文件 → 更新内存配置
/// （新 session 即刻生效）。三步全量落盘，与 HTTP 版语义一致。
///
/// 写入路径由 [`resolve_role_toml_path`] / [`resolve_prompt_path`] 决定，
/// 与 GET 展示的有效路径一致：项目层已有该角色 → 写项目；否则写全局。
/// prompt 写入 runtime 实际读取的位置（项目 `<cwd>/<prompt_file>` 或全局
/// `~/.latte/prompts.d/<basename>`）。
pub fn save_role_config(
    b: &UiBackend,
    req: SaveRoleConfigRequest,
) -> Result<RoleConfigEntry, ApiError> {
    let tpl = {
        let cfg = b.merged.read();
        cfg.roles.get(&req.id).cloned()
    };
    let tpl = tpl.ok_or_else(|| ApiError::not_found(format!("role {:?} not found", req.id)))?;

    // 1. 确定写入路径并重写 TOML（项目已有该角色 → 项目，否则 → 全局）
    let project_dir = agents_config_dir(&b.cwd, &b.agents_config);
    let (path, project_role) = resolve_role_toml_path(&project_dir, &global_agents_dir(), &req.id);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| ApiError::internal(format!("create {}: {e}", dir.display())))?;
    }
    write_role_toml(&path, &tpl, &req).map_err(ApiError::internal)?;

    // 2. prompt 非空 → 写到 runtime 实际读取的有效路径（项目
    // `<cwd>/<prompt_file>` 或全局 `prompts.d/<basename>`；prompt_file
    // 为 None 时用 `prompts/<id>.md`）。
    if !req.prompt.is_empty() {
        let rel = tpl
            .prompt_file
            .clone()
            .unwrap_or_else(|| format!("prompts/{}.md", req.id));
        let p = resolve_prompt_path(&b.cwd, global_root_dir().as_deref(), &rel, project_role);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ApiError::internal(format!("create {}: {e}", parent.display())))?;
        }
        std::fs::write(&p, &req.prompt)
            .map_err(|e| ApiError::internal(format!("write {}: {e}", p.display())))?;
    }

    // 3. 更新内存中的 merged —— 新 session 即刻生效。
    let entry = {
        let mut cfg = b.merged.write();
        match cfg.roles.get_mut(&req.id) {
            Some(t) => {
                t.name = req.name.clone();
                t.icon = req.icon.clone();
                t.model_tier = req.model_tier.clone();
                t.model_chain = req.model_chain.clone();
                t.temperature = req.temperature;
                t.tools = req.tools.clone();
                t.code_paths = req.code_paths.clone();
                if let Some(desc) = &req.description {
                    t.description = desc.clone();
                }
                role_config_entry(b, t)
            }
            None => return Err(ApiError::not_found(format!("role {:?} not found", req.id))),
        }
    };
    // 角色模型指派（model_chain/model_tier）热生效：已加载 session
    // 的 runner 在下一个 turn 边界 / 暂停恢复重试时自动换链。
    hot_reload_resolver(b);
    Ok(entry)
}

/// `POST /api/roles` — 创建新角色：生成默认 RoleTemplate，写入
/// `<agents.d>/<role_id>.toml`，并加入内存配置。
pub fn create_role(
    b: &UiBackend,
    role_id: &str,
    role_name: &str,
) -> Result<RoleConfigEntry, ApiError> {
    // 检查是否已存在
    {
        let cfg = b.merged.read();
        if cfg.roles.contains_key(role_id) {
            return Err(ApiError::bad_request(format!(
                "role {:?} already exists",
                role_id
            )));
        }
    }
    let tpl = latte_agent_core::role::RoleTemplate {
        id: role_id.to_string(),
        name: role_name.to_string(),
        category: "custom".to_string(),
        model_tier: "standard".to_string(),
        model_chain: vec![],
        prompt_file: None,
        temperature: None,
        tools: vec![],
        icon: String::new(),
        skills: vec![],
        code_paths: vec![],
        description: String::new(),
    };
    let agents_dir = agents_config_dir(&b.cwd, &b.agents_config);
    std::fs::create_dir_all(&agents_dir)
        .map_err(|e| ApiError::internal(format!("create {}: {e}", agents_dir.display())))?;
    let path = agents_dir.join(format!("{}.toml", role_id));
    // 序列化为 toml：`[roles.<role_id>]` 节。
    {
        use toml_edit::{value, DocumentMut, Item, Table};
        let mut doc = DocumentMut::new();
        let mut roles = Table::new();
        let mut t = Table::new();
        t["id"] = value(role_id.to_string());
        t["name"] = value(role_name.to_string());
        t["category"] = value("custom");
        t["model_tier"] = value("standard");
        t["icon"] = value("");
        t["model_chain"] = value(toml_edit::Array::new());
        t["tools"] = value(toml_edit::Array::new());
        roles[role_id] = Item::Table(t);
        doc["roles"] = Item::Table(roles);
        std::fs::write(&path, doc.to_string())
            .map_err(|e| ApiError::internal(format!("write {}: {e}", path.display())))?;
    }
    // 加入内存配置
    {
        let mut cfg = b.merged.write();
        cfg.roles.insert(role_id.to_string(), tpl.clone());
    }
    hot_reload_resolver(b);
    Ok(role_config_entry(b, &tpl))
}

/// `DELETE /api/roles/:id` — 删除角色：移除 agents.d 文件（项目 +
/// 全局目录）并从内存配置移除。文件不存在但内存中有角色时仍可删除。
pub fn delete_role(b: &UiBackend, role_id: &str) -> Result<(), ApiError> {
    // 检查内存中是否存在
    {
        let cfg = b.merged.read();
        if !cfg.roles.contains_key(role_id) {
            return Err(ApiError::not_found(format!("role {:?} not found", role_id)));
        }
    }
    // 尝试从项目目录和全局目录删除 toml 文件
    let agents_dir = agents_config_dir(&b.cwd, &b.agents_config);
    let global_dir = global_agents_dir();
    for dir in &[&agents_dir, &global_dir] {
        let path = dir.join(format!("{}.toml", role_id));
        if path.exists() {
            std::fs::remove_file(&path)
                .map_err(|e| ApiError::internal(format!("remove {}: {e}", path.display())))?;
        }
    }
    // 从内存配置移除
    {
        let mut cfg = b.merged.write();
        cfg.roles.remove(role_id);
    }
    hot_reload_resolver(b);
    Ok(())
}

// ─── Chat ─────────────────────────────────────────────────────────

/// `POST /api/chat/send`：向 session 的 controller 提交一条用户消息
/// （恢复 session 此时懒 spawn controller）。立即返回（"已受理"语
/// 义）；产出走 [`subscribe_session`] 的事件流。
pub async fn chat_send(
    b: &UiBackend,
    session_id: Option<&str>,
    message: &str,
) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    ensure_session_persisted(&h).await?;
    // First-message preview for the sidebar entry. Cheap + bounded.
    if h.first_user_msg.lock().is_none() {
        let preview = message.chars().take(80).collect::<String>();
        *h.first_user_msg.lock() = Some(preview);
    }
    controller.submit_input(message).await;
    Ok(())
}

/// `POST /api/chat/command`：特殊命令（/clear 等），与 send 同通道。
pub async fn chat_command(
    b: &UiBackend,
    session_id: Option<&str>,
    command: &str,
) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    let mut args = command.split_whitespace();
    if args.next() == Some("/wf-resume") {
        let (Some(id), None) = (args.next(), args.next()) else {
            return Err(ApiError::bad_request("usage: /wf-resume <wf_id>"));
        };
        return spawn_workflow_resume(b, &h.session_id, Some(id.to_owned()), None)
            .await
            .map(|_| ());
    }
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    ensure_session_persisted(&h).await?;
    controller.submit_input(command).await;
    Ok(())
}

/// `POST /api/chat/role`：切换 session 的活动角色。
pub async fn chat_switch_role(
    b: &UiBackend,
    session_id: Option<&str>,
    role_id: &str,
) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    controller.switch_role(role_id).await;
    Ok(())
}

/// `POST /api/chat/plan-mode`：开关 session 的 plan mode（只读规划
/// 模式）。工具收敛在下一个 turn 边界生效；开关变化经
/// `ChatEvent::PlanModeChanged` 广播给 UI 徽章。
pub async fn chat_set_plan_mode(
    b: &UiBackend,
    session_id: Option<&str>,
    active: bool,
) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    controller.set_plan_mode(active);
    Ok(())
}

/// `POST /api/chat/cancel-turn`：只打断当前正在跑的 turn（用户从
/// `TimeoutWarning` 弹窗里点了「终止当前任务」）。不退出 session，
/// 不删落盘文件；下一次用户输入照常接收。
///
/// 与 `DELETE /api/sessions` 不同：后者是整个 session abort + 落盘
/// 删除（`chat_controller_abort` 语义），这里是 per-turn cancel。
/// 名字上的区分很重要 —— cancel 暗示"这个 turn 不要了，但 session
pub async fn chat_cancel_turn(b: &UiBackend, session_id: Option<&str>) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    if let Some(controller) = h.try_controller() {
        controller.cancel_turn().await;
        Ok(())
    } else {
        Ok(())
    }
}

/// `POST /api/chat/cancel-turn` 带 `sub_id` 的变体：只终止**某一条**
/// 分派（UI 右键 subsession 消息 →「终止此分派」），同一并行波里的
/// 兄弟分派继续跑。
///
/// 与不带 sub_id 的 per-turn cancel 的区别见
/// [`latte_agent_core::sub_cancel`] 的三层取消语义说明。DAG 并行波
/// （如 design_and_plan 的 req_review ‖ code_review）下这个区别是实质
/// 性的：per-turn 取消会连带干掉另一条已跑十几分钟的分派。
///
/// 返回 `Err(ApiError::not_found)` 表示该分派已经结束（或 sub_id 未知），
/// 让前端提示「该分派已结束」而不是假装终止成功。
pub async fn chat_cancel_subagent(
    b: &UiBackend,
    session_id: Option<&str>,
    sub_id: &str,
) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    if latte_agent_core::sub_cancel::cancel_for_session(&h.session_id, sub_id) {
        Ok(())
    } else {
        Err(ApiError::not_found(format!(
            "分派 {sub_id} 已结束或不存在，无需终止"
        )))
    }
}

/// `POST /api/chat/abort` — 终止整个 session（所有 in-flight
/// subagent / workflow / multi-role 全部停止）。不删 session，
/// 归档事件保留。
pub async fn chat_abort(b: &UiBackend, session_id: Option<&str>) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    controller.abort().await;
    // 连带取消该 session 事件流上正在跑的 workflow（如 resume 续
    // 跑的）——它不走 controller 的 cancel_flag，有自己的句柄。
    if let Some(flag) = b.session_workflows.write().remove(h.session_id.as_str()) {
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // 连带取消任务看板派发的 workflow：它只在 `tasks.workflow_cancels`
    // （按 task_id 索引），chat 侧中止本来不触达——补一条反查翻转。
    // 读锁必须先释放再拿写锁：`if let … = b.tasks.read()…` 的读锁临时值活到
    // if-let 体结束，体内再 write() = 同线程自死锁，整个看板 API 随之挂死。
    let owner = b
        .tasks
        .read()
        .task_owning_active_session(h.session_id.as_str());
    if let Some(task_id) = owner {
        b.tasks.write().flip_workflow_cancel(&task_id);
    }
    Ok(())
}

/// `POST /api/chat/pause` — 暂停当前 session。会话保留，正在等待
/// 的下一个 turn 会被挂起，直到收到 resume。若 controller 尚未
/// spawn（磁盘恢复但未激活），无操作。
pub async fn chat_pause(b: &UiBackend, session_id: Option<&str>) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    if let Some(controller) = h.try_controller() {
        controller.pause().await;
    }
    Ok(())
}

/// `POST /api/chat/resume` — 恢复被 `chat_pause` 暂停的 session。
/// 若 controller 尚未 spawn，无操作。
pub async fn chat_resume(b: &UiBackend, session_id: Option<&str>) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    if let Some(controller) = h.try_controller() {
        controller.resume().await;
    }
    Ok(())
}

/// `POST /api/chat/pause-session` — 用户按 ⏸ 打开全 session 暂停门；
/// 非流式当前请求会在继续后重试，流式已有输出/工具在安全边界完成。
pub async fn chat_pause_session(b: &UiBackend, session_id: Option<&str>) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    if let Some(controller) = h.try_controller() {
        controller.pause_session();
    }
    Ok(())
}

/// `POST /api/chat/resume-session` — 与 [`chat_pause_session`] 配对。
///
/// 重启兜底：gate 并未暂停（session 从磁盘恢复、controller 未 spawn
/// 或新 gate 从未 engage）时，旧进程的 workflow task 已随进程消亡，
/// resume 本身是空操作 —— 此时 ▶ 的语义升级为「从 checkpoint 续跑
/// 中断的 workflow」，并补发一条 `Resumed` 同步 UI 暂停态（replay
/// 会把历史 Paused 恢复成 isPaused=true，而本进程 gate 未 engage，
/// 不会有 listener 发 Resumed）。
fn is_live_session_resume(outcome: latte_agent_core::controller::SessionResumeOutcome) -> bool {
    outcome.is_live()
}

pub async fn chat_resume_session(b: &UiBackend, session_id: Option<&str>) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    // 冷启动孤儿：本进程没有存活 workflow，而日志里有「有 Started 无
    // Finished」的 run——它属于已消亡的旧进程，没有任何 task 在等 gate。
    // 此时用户在新进程里 ⏸→▶ 会让 gate 报告「刚被暂停过」，被误判成
    // live resume 而跳过 checkpoint 续跑（实测 ui-46389：▶ 后永远没有
    // 「从断点续跑」）。有存活 workflow 时孤儿判据不成立。
    let resumed_live = match h.try_controller() {
        Some(controller) => {
            let outcome = controller.resume_session().await;
            let orphaned = !controller.has_active_workflow()
                && !outcome.driver_resumed
                && crate::sessions::interrupted_workflow_from_log(&h.event_log).is_some();
            is_live_session_resume(outcome) && !orphaned
        }
        None => false,
    };
    if resumed_live {
        return Ok(());
    }
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    let _ = controller.event_sender().send(ChatEvent::Resumed);
    // controller 已有 seed 时优先使用它；若 controller 在 seed 前就被
    // 懒 spawn，或 seed 因旧版本/并发时序缺失，则直接从 session event_log
    // 找最近的中断 workflow。否则会出现「发出 Resumed 事件但没有任何
    // workflow runtime 被拉起」的空操作，正是重启后 UI 继续按钮失效的表现。
    let resumable_wf_id = controller
        .last_failed_workflow()
        .map(|failed| failed.wf_id)
        .or_else(|| {
            crate::sessions::last_resumable_workflow_from_log(&h.event_log)
                .map(|failed| failed.wf_id)
        });
    if let Some(wf_id) = resumable_wf_id {
        spawn_workflow_resume(b, &h.session_id, Some(wf_id), None).await?;
    }
    Ok(())
}

/// `POST /api/chat/stream-mode` -- 运行时切换 stream/non-stream 模式。
///
/// 设置 `SessionHandle.stream_mode` 的 `Arc<AtomicBool>`，AgentRunner
/// 的 `run_turn` 在下一次模型调用时读取该值决定走 stream 还是 non-stream 路径。
pub async fn set_stream_mode(
    b: &UiBackend,
    session_id: Option<&str>,
    stream: bool,
) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    h.stream_mode
        .store(stream, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// `POST /api/chat/pause-role` — 单独暂停一个角色（多角色 HIL v1.4）。
/// 与整会话的 [`chat_pause`] 正交：被暂停的角色在每轮里被 scheduler
/// 跳过，其余角色照常推进，全局 `SessionState` 不变。底层复用
/// controller 的 `/pause <role>` 输入通道；controller 校验角色是否
/// 存在后，会回发结构化的 `RolePaused` ChatEvent 驱动前端标记。
pub async fn chat_pause_role(
    b: &UiBackend,
    session_id: Option<&str>,
    role_id: &str,
) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    controller.submit_input(&format!("/pause {role_id}")).await;
    Ok(())
}

/// `POST /api/chat/resume-role` — 恢复被 [`chat_pause_role`] 单独暂停
/// 的角色。controller 校验角色处于暂停态后回发 `RoleResumed`
/// ChatEvent。与整会话的 [`chat_resume`] 正交。
pub async fn chat_resume_role(
    b: &UiBackend,
    session_id: Option<&str>,
    role_id: &str,
) -> Result<(), ApiError> {
    let h = resolve_session(b, session_id)?;
    h.touch();
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;
    controller.submit_input(&format!("/resume {role_id}")).await;
    Ok(())
}

#[derive(Serialize)]
pub struct TraceSummary {
    pub session_id: String,
    pub path: String,
    pub size_bytes: u64,
    pub modified_unix: u64,
}

/// `GET /api/traces` — 列出 `$LATTE_HOME/traces` 下全部 .jsonl。
/// 注意锚点是 `LATTE_HOME`/`HOME` 而非 backend cwd。
pub fn list_traces() -> Vec<TraceSummary> {
    let dir = latte_home().join("traces");
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let meta = match e.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let modified_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let session_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .to_string();
        out.push(TraceSummary {
            session_id,
            path: path.display().to_string(),
            size_bytes: meta.len(),
            modified_unix,
        });
    }
    out.sort_by(|a, b| b.modified_unix.cmp(&a.modified_unix));
    out
}

/// `GET /api/traces/:session_id` — 读单个 trace 文件为
/// `{ "session_id", "events": [...] }`。
pub fn read_trace(session_id: &str) -> Result<serde_json::Value, ApiError> {
    let path = latte_home()
        .join("traces")
        .join(format!("{}.jsonl", session_id));
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| ApiError::not_found(format!("trace not found: {e}")))?;
    let mut events = Vec::new();
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            events.push(v);
        }
    }
    Ok(serde_json::json!({
        "session_id": session_id,
        "events": events,
    }))
}

fn latte_home() -> PathBuf {
    std::env::var_os("LATTE_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".latte")))
        .unwrap_or_else(|| PathBuf::from(".latte"))
}

// ─── Subsessions ──────────────────────────────────────────────────

/// `GET /api/subsessions?id=<sub_id>` — 取 delegate 子会话的完整
/// transcript（主聊天只见 summary）。不存在时返回空数组。
///
/// 可选参数 `limit=N`（默认 0 = 全部）。`limit>0` 时走尾部有限读取
/// `read_persisted_last_n`，只返回最近 N 个事件，避免 2.7GB 级超大
/// subsession 文件炸内存 / 超时。
///
/// 读路径：先内存（活读，1h 内）→ 内存 miss 再回查磁盘
///（`subsession_store.read_persisted`）。
pub fn get_subsession(b: &UiBackend, id: &str, limit: usize) -> Vec<serde_json::Value> {
    let result = b
        .subsession_store
        .snapshot_any(id)
        .map(|evs| (evs, false))
        .or_else(|| {
            if limit > 0 {
                b.subsession_store
                    .read_persisted_last_n(id, limit, 5 * 1024 * 1024)
            } else {
                b.subsession_store
                    .read_persisted(id)
                    .map(|evs| (evs, false))
            }
        });
    match result {
        Some((events, truncated)) => {
            let mut v: Vec<serde_json::Value> = events
                .into_iter()
                .filter_map(|e| serde_json::to_value(e).ok())
                .collect();
            if truncated {
                v.push(serde_json::json!({
                    "__truncated__": true,
                    "limit": limit,
                    "note": format!("事件超过显示上限（{}），仅显示最后 {limit} 条。传 limit=0 获取全部。", limit)
                }));
            }
            v
        }
        None => vec![],
    }
}

// ─── Role Graph ───────────────────────────────────────────────────

/// `GET /api/role-graph` — 基于 backend cwd 构建 "role × tool" 图谱。
pub async fn role_graph(b: &UiBackend) -> Result<RoleGraph, ApiError> {
    crate::role_graph::build(&b.cwd, &b.cwd)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))
}

// ─── Self-Loop ────────────────────────────────────────────────────

/// `POST /api/self-loop/start`：校验 → 建 broadcast → spawn node 子
/// 进程。返回 `(响应 JSON, 事件订阅)`：Tauri 适配器需要订阅句柄在
/// spawn 前就绪（避免丢 "started" 事件）；HTTP 壳只用响应 JSON，
/// 事件经 `GET /api/self-loop/events`（[`self_loop_subscribe`]）。
pub async fn self_loop_start(
    b: &UiBackend,
    task: String,
    max_iterations: Option<u32>,
) -> Result<(serde_json::Value, broadcast::Receiver<SelfLoopEvent>), ApiError> {
    let max = max_iterations.unwrap_or(5);
    if task.trim().is_empty() {
        return Err(ApiError::bad_request("task is required"));
    }

    // 原子检查+登记，替代旧裸 `set_progress` 的 TOCTOU：
    // 两并发 start 会让前一个 node 进程事件丢失（progress 被覆盖）。
    let (tx, rx) = broadcast::channel::<SelfLoopEvent>(64);
    if b.self_loop.try_set_progress(tx.clone()).is_err() {
        return Err(ApiError {
            status: 409,
            message: "a self-loop run is already active".into(),
        });
    }

    // 找 self-loop 脚本。
    let self_loop_dir = crate::self_loop::self_loop_dir().map_err(ApiError::not_found)?;
    if !self_loop_dir.exists() {
        return Err(ApiError::not_found(format!(
            "self-loop runner not found at {}. Run `pnpm --dir latte-agent-cli/ui install` first.",
            self_loop_dir.display()
        )));
    }

    // spawn node 子进程跑 self-loop/runner.ts。
    let task_clone = task.clone();
    let self_loop_dir_clone = self_loop_dir.clone();
    tokio::spawn(async move {
        crate::self_loop::run_self_loop_node(task_clone, max, self_loop_dir_clone, tx).await;
    });

    Ok((
        serde_json::json!({
            "started": true,
            "task": task,
            "max_iterations": max,
        }),
        rx,
    ))
}

/// `POST /api/self-loop/stop`。
pub fn self_loop_stop(b: &UiBackend) {
    b.self_loop.clear();
}

/// 订阅 self-loop 进度事件。没有在跑的 self-loop 时返回一个 1-容量
/// 空 channel 的 receiver（前端 start 后重新订阅）。
pub fn self_loop_subscribe(b: &UiBackend) -> broadcast::Receiver<SelfLoopEvent> {
    b.self_loop.subscribe()
}

// ─── Workflows ────────────────────────────────────────────────────

/// `GET /api/workflows`。
pub fn list_workflows(b: &UiBackend) -> Result<Vec<WorkflowSummary>, ApiError> {
    Ok(workflows::list(&b.cwd))
}

/// `GET /api/workflows/:name`。
pub fn get_workflow(b: &UiBackend, name: &str) -> Result<WorkflowDetail, ApiError> {
    workflows::get(&b.cwd, name).map_err(ApiError::not_found)
}

/// 校验表单；errors 非空 → 400（消息为 join 后的全部错误）。
fn validate_form_or_400(b: &UiBackend, form: &WorkflowForm) -> Result<(), ApiError> {
    let v = workflows::validate(form, &b.merged.read());
    if v.ok {
        Ok(())
    } else {
        Err(ApiError::bad_request(v.errors.join("; ")))
    }
}

/// `POST /api/workflows`：先校验，重名（项目或全局）→ 409。
pub fn create_workflow(b: &UiBackend, form: WorkflowForm) -> Result<WorkflowDetail, ApiError> {
    validate_form_or_400(b, &form)?;
    if workflows::exists(&b.cwd, &form.name) {
        return Err(ApiError {
            status: 409,
            message: format!("workflow '{}' already exists", form.name),
        });
    }
    workflows::create(&b.cwd, &form).map_err(ApiError::internal)
}

/// `PUT /api/workflows/:name`：先校验；项目副本原地更新，只有全局
/// 副本时生成项目遮蔽副本；`form.name != name` 即重命名。
pub fn update_workflow(
    b: &UiBackend,
    name: &str,
    form: WorkflowForm,
) -> Result<WorkflowDetail, ApiError> {
    validate_form_or_400(b, &form)?;
    if !workflows::exists(&b.cwd, name) {
        return Err(ApiError::not_found(format!("workflow '{name}' not found")));
    }
    workflows::update(&b.cwd, name, &form).map_err(ApiError::internal)
}

/// `DELETE /api/workflows/:name`：只删项目副本；只有全局副本 → 400。
pub fn delete_workflow(b: &UiBackend, name: &str) -> Result<(), ApiError> {
    workflows::delete(&b.cwd, name).map_err(|e| {
        if e.contains("not found") {
            ApiError::not_found(e)
        } else {
            ApiError::bad_request(e)
        }
    })
}

/// `POST /api/workflows/validate`：只校验，不落盘。
pub fn validate_workflow_form(b: &UiBackend, form: &WorkflowForm) -> ValidateResponse {
    workflows::validate(form, &b.merged.read())
}

/// `GET /api/workflows/:name/toml` — 读取 workflow TOML 源文件原始内容。
pub fn get_workflow_toml(b: &UiBackend, name: &str) -> Result<String, ApiError> {
    get_workflow(b, name).map(|d| d.raw_toml)
}

/// `PUT /api/workflows/:name/toml` — 直接写入 workflow TOML 源文件。
/// 项目副本存在 → 写项目；只有全局副本 → 在项目层生成遮蔽副本。
pub fn put_workflow_toml(b: &UiBackend, name: &str, raw: &str) -> Result<(), ApiError> {
    // 校验 TOML 可解析且 name 匹配
    let doc: toml_edit::DocumentMut = raw
        .parse()
        .map_err(|e| ApiError::bad_request(format!("TOML 解析失败: {e}")))?;
    if doc.get("name").and_then(|v| v.as_str()) != Some(name) {
        return Err(ApiError::bad_request(format!(
            "TOML 中 name 为 {:?}，与请求名称 {name:?} 不匹配",
            doc.get("name").and_then(|v| v.as_str()).unwrap_or("?"),
        )));
    }
    if !workflows::exists(&b.cwd, name) {
        return Err(ApiError::not_found(format!("workflow '{name}' not found")));
    }
    let dir = workflows::project_dir(&b.cwd);
    std::fs::create_dir_all(&dir)
        .map_err(|e| ApiError::internal(format!("create {}: {e}", dir.display())))?;
    let path = dir.join(format!("{name}.toml"));
    std::fs::write(&path, raw)
        .map_err(|e| ApiError::internal(format!("write {}: {e}", path.display())))?;
    Ok(())
}

/// `POST /api/workflows/run` 的请求体。`name`（跑已保存的 workflow）
/// 与 `workflow`（跑编辑器里未保存的表单）必须且只能给一个。
#[derive(Debug, Deserialize)]
pub struct WorkflowRunRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub workflow: Option<WorkflowForm>,
    pub topic: String,
    /// 额外的 `{{var}}` 替换（在 `topic`/output_key 之外，运行前直接
    /// 替换到各 step 的 prompt/task 文本里）。
    #[serde(default)]
    pub vars: Option<HashMap<String, String>>,
}

/// `POST /api/workflows/run`：校验 → 建 broadcast + cancel flag →
/// spawn `run_workflow`。返回 `(响应 JSON, 事件订阅)`，语义同
/// [`self_loop_start`]：Tauri 适配器需要订阅句柄在 spawn 前就绪，
/// HTTP 壳只用响应 JSON，事件走 `GET /api/workflows/run/events`。
pub fn workflow_run_start(
    b: &UiBackend,
    req: WorkflowRunRequest,
) -> Result<(serde_json::Value, broadcast::Receiver<ChatEvent>), ApiError> {
    if req.name.is_some() == req.workflow.is_some() {
        return Err(ApiError::bad_request(
            "exactly one of 'name' or 'workflow' is required",
        ));
    }
    if req.topic.trim().is_empty() {
        return Err(ApiError::bad_request("topic is required"));
    }

    // 解析 def：内联表单 → 直接构造（允许测试未保存的编辑）；
    // name → 从 workflows.d 加载。两条路都先跑 validate。
    let (wf, form) = match (&req.name, &req.workflow) {
        (Some(name), None) => {
            let wf = load_workflow(name, &b.cwd).map_err(ApiError::not_found)?;
            let form = workflows::form_from_def(&wf);
            (wf, form)
        }
        (None, Some(form)) => (workflows::def_from_form(form), form.clone()),
        _ => unreachable!(),
    };
    validate_form_or_400(b, &form)?;

    // 原子检查+登记，替代原来 `is_active()`→`start()` 的 TOCTOU：
    // 两个并发请求同时点「运行测试」时只会有一个真正落到 start，
    // 另一个直接 409，不覆盖前者已建的 tx/cancel。
    let (tx, rx) = broadcast::channel::<ChatEvent>(64);
    let cancel = Arc::new(AtomicBool::new(false));
    let run_id = format!(
        "wfui-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros())
            .unwrap_or(0)
    );
    if b.workflow_run
        .try_start(tx.clone(), cancel.clone(), run_id.clone())
        .is_err()
    {
        return Err(ApiError {
            status: 409,
            message: "a workflow test run is already active".into(),
        });
    }

    // 与 sessions.rs 的 ControllerConfig 一致：default_params 用
    // GenerateParams::default()（session spawn 路径同款，也是
    // controller 里 workflow 工具收到的值）。
    let state = b.workflow_run.clone();
    let merged = Arc::new(b.merged.read().clone());
    let resolver = b.resolver.clone();
    let cwd = b.cwd.clone();
    let topic = req.topic.clone();
    let vars = req.vars.clone();
    let wf_name = wf.name.clone();
    tokio::spawn(async move {
        let mut wf = wf;
        // vars 预替换：直接改各 step 的 prompt/task 文本（engine 只做
        // topic/output_key 替换，不扩展它的签名）。
        if let Some(vars) = vars {
            for step in &mut wf.steps {
                for (k, v) in &vars {
                    step.prompt = step.prompt.replace(&format!("{{{{{k}}}}}"), v);
                    step.task = step.task.replace(&format!("{{{{{k}}}}}"), v);
                }
            }
        }
        // engine 发到内部 channel，forwarder 经 state.broadcast 转发：
        // 同一把锁内记录回放缓冲 + 广播，晚连接的 SSE 客户端能补到
        // 开头的事件（见 WorkflowRunState::broadcast）。
        let (tx_inner, mut rx_inner) = broadcast::channel::<ChatEvent>(64);
        let fwd_state = state.clone();
        let forwarder = tokio::spawn(async move {
            loop {
                match rx_inner.recv().await {
                    Ok(ev) => fwd_state.broadcast(ev),
                    // Lagged 可恢复：内部通道只有 64 格，一个快 run 很
                    // 容易挤爆。此前当成终止条件 → 转发永久停摆，UI 从
                    // 中途开始什么都收不到（含 ask 弹框）。
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        eprintln!("[workflow-run] forwarder 落后，丢弃 {n} 条事件（继续转发）");
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        let ctx = WorkflowRunContext {
            merged,
            resolver,
            default_params: GenerateParams::default(),
            cwd,
            artifact_paths: None,
            event_tx: tx_inner,
            cancel_flag: cancel,
            turn_cancel_flag: None,
            agent_pause_gate: None, // 独立测试 run：无 session gate
            depth: 0,
            // 顶层 run：自己就是嵌套链的根。
            root_wf_id: None,
            // 独立测试 run 无 session：不建 subsession、不走 advisor。
            subsession_store: None,
            session_id: None,
            advisor_gate: None,
            advisor_pause: None,
            staging: None,
            // 顶层 run 自己建（见 run_workflow_inner），宿主传 None。
            dispatch_budget: None,
            token_budget: None,
        };
        let _ = run_workflow(&wf, &topic, &ctx).await;
        // engine 返回后丢掉 tx_inner 关闭内部 channel，forwarder 排空后退出。
        drop(ctx);
        let _ = forwarder.await;
        state.clear();
    });

    Ok((
        serde_json::json!({
            "started": true,
            "run_id": run_id,
            "name": wf_name,
        }),
        rx,
    ))
}

/// `POST /api/workflows/run/stop`。
pub fn workflow_run_stop(b: &UiBackend) {
    b.workflow_run.cancel();
}

/// 订阅测试运行事件并带回放缓冲（订阅前已发出的事件）。没有在跑的
/// run 时返回空 history + 1-容量空 channel 的 receiver。
pub fn workflow_run_subscribe(b: &UiBackend) -> (Vec<ChatEvent>, broadcast::Receiver<ChatEvent>) {
    b.workflow_run.subscribe_with_history()
}

/// `POST /api/workflows/resume` 的请求体。
#[derive(Debug, Deserialize)]
pub struct WorkflowResumeRequest {
    /// 哪个 session 的事件流上跑续跑（事件回该 session 的 SSE / event_log）。
    pub session_id: String,
    /// 显式指定失败 run 的 checkpoint wf_id。缺省 → 读 controller 的
    /// `last_failed_workflow` 快照（冷启动 session 由 sessions.rs 从
    /// event_log 反向扫描 seed），即「续跑最近一次失败」。
    #[serde(default)]
    pub wf_id: Option<String>,
    /// 可选 topic 覆盖；空/缺省回退到 checkpoint 里的 topic。
    #[serde(default)]
    pub topic: Option<String>,
}

/// `POST /api/workflows/resume`：校验 → 注册 cancel 句柄 → spawn
/// `run_workflow_resume`。与 [`workflow_run_start`] 不同，续跑复用
/// **session 的** event broadcast（不是独立测试 run 的 channel），
/// 前端无需新建 SSE 连接，事件自然出现在聊天面板。
pub async fn workflow_resume(
    b: &UiBackend,
    req: WorkflowResumeRequest,
) -> Result<serde_json::Value, ApiError> {
    spawn_workflow_resume(b, &req.session_id, req.wf_id, req.topic).await
}

/// 续跑共享实现：`workflow_resume` 与 `chat_resume_session` 的
/// 重启兜底共用。`wf_id` 缺省 = 该 session 最近可续跑的 workflow
/// （实时事件流由 controller 内部订阅者维护；冷启动由 sessions.rs
/// 从 event_log seed，含「中断未完成」的 run）。
async fn spawn_workflow_resume(
    b: &UiBackend,
    session_id: &str,
    wf_id: Option<String>,
    topic: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    spawn_workflow_resume_for_choice(b, session_id, wf_id, topic, None).await
}

async fn spawn_workflow_resume_for_choice(
    b: &UiBackend,
    session_id: &str,
    wf_id: Option<String>,
    topic: Option<String>,
    choice_id: Option<&str>,
) -> Result<serde_json::Value, ApiError> {
    let h = resolve_session(b, Some(session_id))?;
    let controller = h
        .controller_or_spawn()
        .await
        .map_err(|e| ApiError::internal(format!("spawn controller: {e}")))?;

    if controller.has_active_workflow() {
        return Err(ApiError {
            status: 409,
            message: "a workflow is already running on this session".into(),
        });
    }

    // 续跑目标：显式 wf_id 优先；缺省 = 该 session 最近可续跑的
    // workflow。
    let wf_id = match wf_id {
        Some(id) => id,
        None => {
            controller
                .last_failed_workflow()
                .ok_or_else(|| {
                    ApiError::not_found("this session has no failed workflow to resume")
                })?
                .wf_id
        }
    };

    // at-most-one-per-session guard：同一 session 事件流上同时跑两个
    // workflow 会让 WorkflowStarted/Step/Finished 事件交错无法分辨。
    // 先于 checkpoint 校验注册：409（已在跑）优先于 404（目标无效）。
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut runs = b.session_workflows.write();
        if let Some(flag) = runs.get(session_id) {
            if !flag.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(ApiError {
                    status: 409,
                    message: "a workflow is already running on this session".into(),
                });
            }
        }
        runs.insert(session_id.to_string(), cancel.clone());
    }
    // Bind cleanup to this exact run, not merely the reusable session id.
    // An old workflow may finish after abort removed it and a new run has
    // already claimed the same id; its guard must not delete the new owner.
    let _release = SessionWorkflowGuard {
        runs: b.session_workflows.clone(),
        session_id: session_id.to_string(),
        owner: cancel.clone(),
    };

    // 启动前校验：checkpoint 存在（load_checkpoint 内含 wf_id 安全
    // 检查：拒绝空 / 含路径分隔符 / `..`），workflow 定义可加载。
    // 校验失败要释放刚注册的 guard，否则会永久堵住这个 session。
    let cwd = h.agent_cwd();
    ensure_session_persisted(&h).await?;
    if let Some(choice_id) = choice_id {
        let current = latte_agent_core::pending_ask::load(&cwd, choice_id);
        if !current.is_some_and(|record| record.wf_id == wf_id && record.answer.is_some() && !record.recovery_done)
            || controller.has_active_workflow()
        {
            return Err(ApiError { status: 409, message: "choice recovery is no longer available for this run".into() });
        }
    }
    let mut ckpt = load_checkpoint(&cwd, &wf_id).map_err(ApiError::not_found)?;
    latte_agent_core::pending_ask::resume_choices(&cwd, Some(session_id), &wf_id, &ckpt)
        .map_err(|message| ApiError { status: 409, message })?;
    let wf = load_workflow(&ckpt.workflow_name, &cwd)
        .or_else(|_| load_workflow(&ckpt.workflow_name, &b.cwd))
        .map_err(ApiError::not_found)?;

    let (merged_cfg, advisor_gate) = b.workflow_cfg_snapshot();
    ckpt.recover_legacy_exports(&cwd, &wf, topic.as_deref().unwrap_or_default())
        .map_err(|message| ApiError { status: 409, message })?;
    latte_agent_core::workflow::validate_parallel_launch(&wf, &ckpt, &merged_cfg)
        .map_err(|message| ApiError { status: 409, message })?;
    let resume_topic = topic.as_deref().filter(|topic| !topic.trim().is_empty())
        .unwrap_or(&ckpt.topic);
    latte_agent_core::workflow::prepare_tool_effects_for_resume(&cwd, &wf_id, &wf, &ckpt, resume_topic)
        .map_err(|message| ApiError { status: 409, message })?;

    // 配置与 advisor 闸门在**同一次读锁**里取齐（见 workflow_cfg_snapshot）。
    let ctx = WorkflowRunContext {
        merged: merged_cfg,
        resolver: b.resolver.clone(),
        default_params: GenerateParams::default(),
        // 续跑必须落在这个 session 自己的工作空间（git worktree），
        // 不能退回项目根。有已跟踪的 .latte 文件时，工作树可能有自己的状态目录。
        cwd,
        artifact_paths: None,
        event_tx: controller.event_sender(),
        cancel_flag: cancel,
        // step 已无硬超时，必须给用户留 per-turn 逃生口：点「终止当前
        // 任务」→ cancel_turn 置位本旗标 → 卡住的 step 在下个 500ms
        // tick 被中止，session 保留。传 None 会让续跑的 run 只能靠
        // session cancel_flag 一按全杀。
        turn_cancel_flag: Some(controller.session_turn_cancel_flag()),
        // 与任务看板派发的 run 同款：用户 ⏸ 时续跑也一起冻结。
        agent_pause_gate: Some(controller.session_pause_gate()),
        depth: 0,
        // 顶层 run：自己就是嵌套链的根。
        root_wf_id: None,
        // 续跑跑在真实 session 事件流上：分派建 subsession（UI 右键
        // 可查日志）、过 advisor gate + 返回审查，与 manager 的
        // delegate / workflow 工具一致。
        subsession_store: Some(b.subsession_store.clone()),
        session_id: Some(session_id.to_string()),
        advisor_gate,
        advisor_pause: Some(controller.advisor_pause_gate()),
        staging: None,
        // 顶层 run 自己建（见 run_workflow_inner），宿主传 None。
        dispatch_budget: None,
        token_budget: None,
    };
    let wf_name = wf.name.clone();
    let resp_wf_id = wf_id.clone();
    let topic = topic.unwrap_or_default();
    // guard 的释放交给 drop：此前是 `run_workflow_resume(...).await` 之后
    // 才 `remove(&sid)`，执行链上任意 panic 都会 unwind 跳过那一行，留下
    // 一条 flag=false 的僵尸条目 —— 而 409 的判据正是 `!flag.load()`，
    // 于是这个 session 之后所有续跑永远 409，只能靠 chat_abort 或重启
    // 自愈。RAII 版无论正常返回、panic、还是 task 被 abort 都会释放；
    // owner identity 又保证旧 run 晚退时不会删掉同 session 的新 run。
    tokio::spawn(async move {
        let _release = _release;
        let _ = run_workflow_resume(&wf, &topic, &ctx, &wf_id).await;
        // `_release` 在这里 drop：释放 guard，失败事件里的新 wf_id 可再续跑。
    });

    Ok(serde_json::json!({
        "started": true,
        "wf_id": resp_wf_id,
        "name": wf_name,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 进程级 mutex，串行化测试里对 `LATTE_HOME` / `HOME` 的修改。
    /// `cargo test` 多线程跑测试，env 变量是进程级的，不锁会互相踩。
    ///
    /// `pub(super)`：兄弟测试模块（`tool_doc_tests`）也改 `LATTE_HOME`，
    /// 必须共用这一把——各自一把等于没锁。
    pub(super) static ENV_LOCK: std::sync::LazyLock<parking_lot::Mutex<()>> =
        std::sync::LazyLock::new(|| parking_lot::Mutex::new(()));

    /// 把 `LATTE_HOME` 重定向到临时目录跑 `f`，结束后恢复原值。
    /// 防止测试环境真实的 `~/.latte/models.d` 全局层污染结果。
    fn with_isolated_home<T>(f: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock();
        let home = tempfile::tempdir().unwrap();
        let prev = std::env::var("LATTE_HOME").ok();
        std::env::set_var("LATTE_HOME", home.path());
        let result = f();
        match prev {
            Some(v) => std::env::set_var("LATTE_HOME", v),
            None => std::env::remove_var("LATTE_HOME"),
        }
        result
    }

    #[test]
    fn build_role_info_is_sorted() {
        let cfg = AgentConfig::default();
        let v = build_role_info(&cfg);
        assert!(v.is_empty());
    }

    /// 写一个 `[roles.<id>]` TOML 文件到 `<dir>/<id>.toml`。
    fn write_role_file(dir: &std::path::Path, id: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(format!("{id}.toml"));
        std::fs::write(
            &path,
            format!("[roles.{id}]\nid = \"{id}\"\nname = \"N\"\n"),
        )
        .unwrap();
        path
    }

    #[test]
    fn resolve_role_toml_prefers_project_when_section_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project_agents");
        let global = tmp.path().join("global_agents");
        let pp = write_role_file(&project, "pm");
        let gp = write_role_file(&global, "pm");
        let (path, is_project) = resolve_role_toml_path(&project, &global, "pm");
        assert!(is_project);
        assert_eq!(path, pp);
        // 项目文件存在但不含 [roles.pm] 节 → 落全局
        std::fs::write(&pp, "roles = {}\n").unwrap();
        let (path, is_project) = resolve_role_toml_path(&project, &global, "pm");
        assert!(!is_project);
        assert_eq!(path, gp);
        // 两边都没有 → 全局保存目标
        let (path, is_project) = resolve_role_toml_path(&project, &global, "ghost");
        assert!(!is_project);
        assert_eq!(path, global.join("ghost.toml"));
    }

    #[test]
    fn resolve_prompt_path_mirrors_runtime_order() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("ws");
        let global_root = tmp.path().join("global");
        // 1. 项目 prompt 存在 → 项目路径
        std::fs::create_dir_all(cwd.join("prompts")).unwrap();
        let project_prompt = cwd.join("prompts/pm.md");
        std::fs::write(&project_prompt, "project").unwrap();
        assert_eq!(
            resolve_prompt_path(&cwd, Some(&global_root), "prompts/pm.md", false),
            project_prompt
        );
        // 2. 项目没有、全局 prompts.d 有 → 全局路径（即使角色在项目层）
        std::fs::remove_file(&project_prompt).unwrap();
        std::fs::create_dir_all(global_root.join("prompts.d")).unwrap();
        let global_prompt = global_root.join("prompts.d/pm.md");
        std::fs::write(&global_prompt, "global").unwrap();
        assert_eq!(
            resolve_prompt_path(&cwd, Some(&global_root), "prompts/pm.md", true),
            global_prompt
        );
        // 3. 都没有 → 项目角色给项目保存目标，全局角色给全局保存目标
        std::fs::remove_file(&global_prompt).unwrap();
        assert_eq!(
            resolve_prompt_path(&cwd, Some(&global_root), "prompts/pm.md", true),
            project_prompt
        );
        assert_eq!(
            resolve_prompt_path(&cwd, Some(&global_root), "prompts/pm.md", false),
            global_prompt
        );
        // 4. 绝对路径不做全局回退
        let abs = tmp.path().join("abs.md");
        assert_eq!(
            resolve_prompt_path(&cwd, Some(&global_root), abs.to_str().unwrap(), false),
            abs
        );
    }

    #[test]
    fn read_role_prompt_falls_back_to_global_prompts_d() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("ws");
        let global_root = tmp.path().join("global");
        std::fs::create_dir_all(global_root.join("prompts.d")).unwrap();
        std::fs::write(
            global_root.join("prompts.d/custom_role.md"),
            "global prompt",
        )
        .unwrap();
        let tpl = latte_agent_core::role::RoleTemplate {
            id: "custom_role".into(),
            name: "Custom".into(),
            category: "custom".into(),
            model_tier: "standard".into(),
            model_chain: vec![],
            prompt_file: Some("prompts/custom_role.md".into()),
            temperature: None,
            tools: vec![],
            icon: String::new(),
            skills: vec![],
            code_paths: vec![],
            description: String::new(),
        };
        // cwd 下没有文件 → 读全局 prompts.d
        assert_eq!(
            read_role_prompt(&cwd, Some(&global_root), &tpl),
            "global prompt"
        );
        // cwd 下有了 → 项目优先
        std::fs::create_dir_all(cwd.join("prompts")).unwrap();
        std::fs::write(cwd.join("prompts/custom_role.md"), "project prompt").unwrap();
        assert_eq!(
            read_role_prompt(&cwd, Some(&global_root), &tpl),
            "project prompt"
        );
    }

    /// 构造一个只含注入角色（无磁盘层）的测试 backend。
    fn test_backend(cwd: &Path) -> UiBackend {
        let mut cfg = AgentConfig::default();
        cfg.roles.insert(
            "reload_ghost_9f3b".to_string(),
            latte_agent_core::role::RoleTemplate {
                id: "reload_ghost_9f3b".into(),
                name: "Ghost".into(),
                category: "custom".into(),
                model_tier: "standard".into(),
                model_chain: vec!["stale-model".into()],
                prompt_file: None,
                temperature: None,
                tools: vec![],
                icon: String::new(),
                skills: vec![],
                code_paths: vec![],
                description: String::new(),
            },
        );
        let resolver =
            latte_agent_core::model_resolver::ModelResolver::from_config(&cfg).expect("resolver");
        UiBackend::new(crate::UiBackendConfig {
            agent_config: cfg,
            model_resolver: resolver,
            role: None,
            tier: None,
            model_id: None,
            cwd: Some(cwd.to_path_buf()),
            agents_config: ".latte/agents.d".into(),
        })
        .expect("backend")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_forks_keep_distinct_ids_and_histories() {
        const FORK_COUNT: usize = 16;
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(test_backend(dir.path()));
        let source = create_session(&backend).await.unwrap();
        let events: Vec<_> = (0..FORK_COUNT)
            .map(|index| {
                serde_json::json!({ "type": "UserMessage", "text": format!("Message {index}") })
            })
            .collect();
        let start = Arc::new(tokio::sync::Barrier::new(FORK_COUNT));
        let mut forks = tokio::task::JoinSet::new();
        for end in 1..=FORK_COUNT {
            let backend = backend.clone();
            let source_id = source.session_id.clone();
            let prefix = events[..end].to_vec();
            let start = start.clone();
            forks.spawn(async move {
                start.wait().await;
                let fork = fork_session(&backend, &source_id, prefix.clone())
                    .await
                    .unwrap();
                (fork.session_id, prefix)
            });
        }

        let mut branches = HashMap::new();
        while let Some(branch) = forks.join_next().await {
            let (id, prefix) = branch.unwrap();
            assert_ne!(id, source.session_id);
            assert!(
                branches.insert(id.clone(), prefix).is_none(),
                "duplicate fork ID: {id}"
            );
        }
        assert_eq!(branches.len(), FORK_COUNT);

        let restored = test_backend(dir.path());
        for (id, prefix) in branches {
            for backend in [backend.as_ref(), &restored] {
                let history: Vec<_> = session_history(backend, &id)
                    .unwrap()
                    .into_iter()
                    .filter(|event| event["type"] == "UserMessage")
                    .collect();
                assert_eq!(history, prefix, "fork {id} must retain its own history");
            }
        }
    }

    #[tokio::test]
    async fn shared_session_workspace_survives_until_the_last_fork_is_deleted() {
        use latte_agent_core::task_worktree::TaskWorktree;

        for (delete_source_first, legacy_fork, unmerged_work) in
            [(false, false, false), (true, false, false), (true, true, true)]
        {
            let dir = tempfile::tempdir().unwrap();
            let git = |args: &[&str]| {
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(dir.path())
                    .output()
                    .unwrap()
            };
            for args in [
                &["init", "-q", "-b", "main"][..],
                &["config", "user.name", "Latte Test"],
                &["config", "user.email", "latte@example.invalid"],
                &["commit", "--allow-empty", "-qm", "initial"],
            ] {
                let output = git(args);
                assert!(output.status.success(), "{args:?}: {output:?}");
            }
            let backend = test_backend(dir.path());
            let owner = crate::allocate_session_id();
            let workspace = TaskWorktree::create_session_workspace(dir.path(), &owner).unwrap();
            assert_ne!(workspace, dir.path());
            create_session_with_id(&backend, owner.clone(), Some(&workspace)).await.unwrap();
            let fork = fork_session(
                &backend,
                &owner,
                vec![serde_json::json!({"type":"UserMessage", "text":"shared workspace"})],
            )
            .await
            .unwrap()
            .session_id;
            let (first, last) = if delete_source_first { (&owner, &fork) } else { (&fork, &owner) };
            if unmerged_work {
                std::fs::write(workspace.join("work.txt"), "preserve this work").unwrap();
            }
            delete_session(&backend, first).await.unwrap();
            assert!(workspace.is_dir());
            assert_eq!(resolve_session(&backend, Some(last)).unwrap().agent_cwd(), workspace);

            let backend = if delete_source_first {
                if legacy_fork {
                    let history = crate::sessions::SessionPersist::dir_for(dir.path())
                        .join(format!("{fork}.jsonl"));
                    let contents = std::fs::read_to_string(&history).unwrap();
                    let (meta, events) = contents.split_once('\n').unwrap();
                    let mut meta: serde_json::Value = serde_json::from_str(meta).unwrap();
                    meta.as_object_mut().unwrap().remove("workspace_owner");
                    std::fs::write(history, format!("{meta}\n{events}")).unwrap();
                } else {
                    assert_eq!(resolve_session(&backend, Some(last)).unwrap().workspace_owner(), Some(owner.clone()));
                }
                drop(backend);
                test_backend(dir.path())
            } else {
                backend
            };
            delete_session(&backend, last).await.unwrap();
            assert!(!workspace.exists(), "last reference should release the workspace");
            let branch = format!("latte/task/{owner}");
            let output = git(&["show", &format!("{branch}:work.txt")]);
            if unmerged_work {
                assert!(output.status.success(), "{output:?}");
                assert_eq!(output.stdout, b"preserve this work");
            } else {
                assert!(!git(&["rev-parse", "--verify", &branch]).status.success());
            }
        }
    }

    #[tokio::test]
    async fn fork_history_io_failure_leaves_no_session_to_restore() {
        for (blocked_dir, phase) in [("tmp", "stage"), ("ui-sessions", "publish")] {
            let dir = tempfile::tempdir().unwrap();
            let backend = test_backend(dir.path());
            backend.merged.write().advisor.enabled = Some(false);
            let source = create_session(&backend).await.unwrap();
            let state_dir = dir.path().join(".latte");
            let blocked = state_dir.join(blocked_dir);
            let saved = state_dir.join("saved-dir");
            std::fs::create_dir_all(&state_dir).unwrap();
            if blocked.is_dir() {
                std::fs::rename(&blocked, &saved).unwrap();
            }
            std::fs::write(&blocked, "not a directory").unwrap();

            let error = fork_session(
                &backend,
                &source.session_id,
                vec![
                    serde_json::json!({"type": "UserMessage", "text": "first"}),
                    serde_json::json!({"type": "RoleTurn", "role_id": "manager", "content": "answer"}),
                ],
            )
            .await
            .err()
            .expect("fork must fail when history cannot be saved");
            assert_eq!(error.status, 500);
            assert!(error.message.contains(phase), "{error:?}");
            assert_eq!(backend.sessions.read().len(), 1);
            assert_eq!(std::fs::read_to_string(&blocked).unwrap(), "not a directory");

            let staging_dir = state_dir.join("tmp");
            if staging_dir.is_dir() {
                assert!(std::fs::read_dir(staging_dir).unwrap().next().is_none());
            }
            std::fs::remove_file(blocked).unwrap();
            if saved.is_dir() {
                std::fs::rename(saved, state_dir.join(blocked_dir)).unwrap();
            }
            assert!(test_backend(dir.path()).sessions.read().is_empty());
        }
    }

    #[test]
    fn reload_roles_picks_up_external_file_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("ws");
        let agents = cwd.join(".latte/agents.d");
        std::fs::create_dir_all(&agents).unwrap();
        let role_file = agents.join("pm.toml");
        std::fs::write(
            &role_file,
            "[roles.pm]\nid = \"pm\"\nname = \"PM\"\ncategory = \"management\"\nmodel_tier = \"standard\"\nmodel_chain = [\"a\", \"b\"]\n",
        )
        .unwrap();
        let b = test_backend(&cwd);
        let no_global = tmp.path().join("no-such-global");

        // 首次重载：磁盘角色替换内存注入角色
        reload_roles_from_disk_with(&b, &no_global);
        {
            let cfg = b.merged.read();
            assert_eq!(cfg.roles["pm"].model_chain, vec!["a", "b"]);
            assert!(!cfg.roles.contains_key("reload_ghost_9f3b"));
        }
        // 外部编辑器改了文件 → 再次重载后表单数据随之更新
        std::fs::write(
            &role_file,
            "[roles.pm]\nid = \"pm\"\nname = \"PM\"\ncategory = \"management\"\nmodel_tier = \"standard\"\nmodel_chain = [\"c\"]\n",
        )
        .unwrap();
        reload_roles_from_disk_with(&b, &no_global);
        assert_eq!(b.merged.read().roles["pm"].model_chain, vec!["c"]);
    }

    #[test]
    fn reload_roles_keeps_memory_when_no_disk_layers() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("ws");
        std::fs::create_dir_all(&cwd).unwrap();
        let b = test_backend(&cwd);
        reload_roles_from_disk_with(&b, &tmp.path().join("no-such-global"));
        // 磁盘两层都没有角色 → 内存配置原样保留
        assert!(b.merged.read().roles.contains_key("reload_ghost_9f3b"));
    }

    #[test]
    fn advisor_put_writes_global_file_and_updates_merged() {
        with_isolated_home(|| {
            let tmp = tempfile::tempdir().unwrap();
            let cwd = tmp.path().join("ws");
            std::fs::create_dir_all(&cwd).unwrap();
            let b = test_backend(&cwd);

            // 默认开、无 project 覆盖。
            let s = get_advisor(&b);
            assert!(s.enabled);
            assert_eq!(s.project_override, None);

            // PUT false → 全局文件落盘 + merged 同步。
            let s = put_advisor(&b, false).expect("put false");
            assert!(!s.enabled);
            assert!(!b.merged.read().advisor.enabled());
            let written = std::fs::read_to_string(&s.file).expect("advisor.toml written");
            assert!(written.contains("[advisor]"), "{written}");
            assert!(written.contains("enabled = false"), "{written}");
            assert!(s.file.ends_with("agents.d/advisor.toml"), "{}", s.file);

            // GET 回读一致；PUT true 恢复。
            assert!(!get_advisor(&b).enabled);
            let s = put_advisor(&b, true).expect("put true");
            assert!(s.enabled);
            assert!(b.merged.read().advisor.enabled());
        });
    }

    #[test]
    fn advisor_project_override_wins_over_global_put() {
        with_isolated_home(|| {
            let tmp = tempfile::tempdir().unwrap();
            let cwd = tmp.path().join("ws");
            let agents = cwd.join(".latte/agents.d");
            std::fs::create_dir_all(&agents).unwrap();
            // project 层显式声明 enabled = true。
            std::fs::write(agents.join("advisor.toml"), "[advisor]\nenabled = true\n").unwrap();
            let b = test_backend(&cwd);

            // PUT false 写全局层成功，但生效值仍以 project 为准。
            let s = put_advisor(&b, false).expect("put false");
            assert!(s.enabled, "project 覆盖时生效值不变");
            assert_eq!(s.project_override, Some(true));
            assert!(b.merged.read().advisor.enabled());
            // 全局文件确实写了（等 project 覆盖移除后生效）。
            let written = std::fs::read_to_string(&s.file).expect("advisor.toml written");
            assert!(written.contains("enabled = false"), "{written}");
        });
    }

    #[test]
    fn reload_roles_global_fills_empty_project_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("ws");
        let agents = cwd.join(".latte/agents.d");
        std::fs::create_dir_all(&agents).unwrap();
        // 项目层有 pm 但 model_chain 为空
        std::fs::write(
            agents.join("pm.toml"),
            "[roles.pm]\nid = \"pm\"\nname = \"PM\"\ncategory = \"management\"\nmodel_tier = \"standard\"\n",
        )
        .unwrap();
        // 全局层同 id 带 model_chain → 应补齐
        let global = tmp.path().join("global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            global.join("pm.toml"),
            "[roles.pm]\nid = \"pm\"\nname = \"PM Global\"\ncategory = \"management\"\nmodel_tier = \"standard\"\nmodel_chain = [\"g1\"]\nicon = \"📋\"\n",
        )
        .unwrap();
        let b = test_backend(&cwd);
        reload_roles_from_disk_with(&b, &global);
        let cfg = b.merged.read();
        let pm = &cfg.roles["pm"];
        assert_eq!(pm.model_chain, vec!["g1"]);
        assert_eq!(pm.icon, "📋");
        // 项目层已声明的字段不被全局覆盖
        assert_eq!(pm.name, "PM");
    }
    /// 角色编辑器接收的 `available_models` 应来自合并后的 catalog，
    /// 排序按 (provider, name)，来源标签按磁盘扫描结果标注。
    /// 用隔离的 LATTE_HOME，避免测试环境真实的 `~/.latte/models.d`
    /// 全局层污染结果。
    #[test]
    fn enumerate_available_models_returns_sorted_merged_catalog() {
        with_isolated_home(|| {
            let tmp = tempfile::tempdir().unwrap();
            let cwd = tmp.path().join("ws");
            std::fs::create_dir_all(&cwd).unwrap();
            let b = test_backend(&cwd);
            // 注入三个 catalog model（无磁盘文件 → source = "catalog"）。
            let new_models = vec![
                ModelDef {
                    name: "zeta".into(),
                    api: "openai".into(),
                    provider: "openai".into(),
                    base_url: "https://x".into(),
                    api_key: "k".into(),
                    context_window: 1,
                    max_tokens: 1,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: None,
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                },
                ModelDef {
                    name: "alpha".into(),
                    api: "anthropic".into(),
                    provider: "anthropic".into(),
                    base_url: "https://x".into(),
                    api_key: "k".into(),
                    context_window: 1,
                    max_tokens: 1,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: None,
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                },
                ModelDef {
                    name: "beta".into(),
                    api: "openai".into(),
                    provider: "openai".into(),
                    base_url: "https://x".into(),
                    api_key: "k".into(),
                    context_window: 1,
                    max_tokens: 1,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: None,
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                },
            ];
            b.merged.write().models.models = new_models;
            let out = enumerate_available_models(&b);
            // 按 provider 后按 name 排序：anthropic/alpha 在最前（provider 字典序）
            // openai 的 alpha (beta) 和 zeta 按字母序紧随其后。
            let names: Vec<&str> = out.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names, vec!["alpha", "beta", "zeta"]);
            // 全部 source = "catalog"（无磁盘文件），key = provider/name。
            for m in &out {
                assert_eq!(m.source, "catalog", "{:?}", m);
                assert_eq!(m.key, format!("{}/{}", m.provider, m.name));
            }
        });
    }

    /// 项目 `.latte/models.d/<provider>__<id>.toml` 存在时，对应 model
    /// 的 source 标签应为 "project"。用隔离的 LATTE_HOME 避免真实
    /// 全局层污染。
    #[test]
    fn enumerate_available_models_labels_disk_source_project() {
        with_isolated_home(|| {
            let tmp = tempfile::tempdir().unwrap();
            let cwd = tmp.path().join("ws");
            std::fs::create_dir_all(cwd.join(".latte/models.d")).unwrap();
            let project_path = cwd.join(".latte/models.d/openai__alpha.toml");
            std::fs::write(
                &project_path,
                r#"name = "alpha"
api = "openai"
provider = "openai"
base_url = "https://x"
api_key = "k"
context_window = 1
max_tokens = 1
"#,
            )
            .unwrap();
            let b = test_backend(&cwd);
            b.merged.write().models.models = vec![ModelDef {
                name: "alpha".into(),
                api: "openai".into(),
                provider: "openai".into(),
                base_url: "https://x".into(),
                api_key: "k".into(),
                context_window: 1,
                max_tokens: 1,
                omit_max_tokens: false,
                max_tokens_field: Default::default(),
                prompt_cache: false,
                prompt_cache_key: None,
                supports_thinking: false,
                supports_vision: false,
                supports_image_generation: false,
                cost_per_million_input: None,
                cost_per_million_output: None,
                tier: None,
                enabled: true,
                retry_policy: Default::default(),
                timeout_secs: None,
                response_headers_timeout_secs: None,
                first_event_timeout_secs: None,
                idle_timeout_secs: None,
            }];
            let out = enumerate_available_models(&b);
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].name, "alpha");
            assert_eq!(out[0].provider, "openai");
            assert_eq!(out[0].source, "project");
            assert_eq!(out[0].key, "openai/alpha");
        });
    }
}

// ─── Logs ────────────────────────────────────────────────────────

/// 日志条目：一行 ui-session 日志文件的内容。
#[derive(Serialize)]
pub struct LogEntry {
    /// 日志文件名（如 `ui-536900-1784574560320.jsonl`）
    pub file: String,
    /// 日志文件大小（字节）
    pub size: u64,
    /// 日志文件修改时间（unix 毫秒）
    pub modified: u64,
    /// 日志内容行（最多返回 last_n 行）
    pub lines: Vec<String>,
}

/// `GET /api/logs` — 列出 `<cwd>/.latte/ui-sessions/` 下的日志文件。
/// 支持 `?file=<name>&tail=30` 参数读取指定文件尾部。
pub fn list_logs(
    b: &UiBackend,
    file: Option<&str>,
    tail: Option<usize>,
) -> Result<Vec<LogEntry>, ApiError> {
    let sessions_dir = b.cwd.join(".latte").join("ui-sessions");
    if !sessions_dir.exists() {
        return Ok(vec![]);
    }
    let tail_n = tail.unwrap_or(20);
    let mut entries: Vec<LogEntry> = Vec::new();

    let mut dir_entries: Vec<_> = match std::fs::read_dir(&sessions_dir) {
        Ok(rd) => rd.filter_map(|e| e.ok()).collect(),
        Err(_) => return Ok(vec![]),
    };
    dir_entries.sort_by_key(|e| e.path().to_string_lossy().to_string());

    for entry in dir_entries {
        let path = entry.path();
        if path.extension().map_or(true, |ext| ext != "jsonl") {
            continue;
        }
        let file_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };

        // 如果指定了具体文件，只读取那个文件
        if let Some(target) = file {
            if file_name != target {
                continue;
            }
            let content = match std::fs::read_to_string(&path) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let all_lines: Vec<&str> = content.lines().collect();
            let total = all_lines.len();
            let start = if total > tail_n { total - tail_n } else { 0 };
            let lines: Vec<String> = all_lines[start..]
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    let line_num = start + i + 1;
                    format!("{line_num}: {l}")
                })
                .collect();
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            return Ok(vec![LogEntry {
                file: file_name,
                size: meta.len(),
                modified,
                lines,
            }]);
        }

        // 否则只列出文件元信息（不读内容）
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        entries.push(LogEntry {
            file: file_name,
            size: meta.len(),
            modified,
            lines: vec![],
        });
    }

    Ok(entries)
}

// ─── Tools（工具管理） ─────────────────────────────────────────────

/// `GET /api/tools` 的返回：所有工具及其启用/禁用状态。
#[derive(Serialize)]
pub struct ToolsListResponse {
    pub tools: Vec<crate::tools::ToolEntry>,
    /// 当前被禁用的工具 ID 列表（方便 UI 快速判断全选状态）。
    pub disabled: Vec<String>,
    /// 已连接的外部 MCP server 命令列表（UI 展示「外部工具来自哪里」）。
    pub mcp_servers: Vec<String>,
}

/// `GET /api/tools` — 列出所有可用工具，标记启用状态与文档状态。
/// `enumerate()` 总是立即返回（预热完成前返回 fallback 列表），不阻塞。
pub async fn list_tools(b: &UiBackend) -> Result<ToolsListResponse, ApiError> {
    let mut tools = crate::tools::enumerate()
        .await
        .map_err(|e| ApiError::internal(format!("enumerate tools: {e}")))?;
    let store = crate::tools::ToolsStore::new(&b.cwd);
    for tool in &mut tools {
        tool.enabled = store.is_enabled(&tool.id);
    }
    // 「这个工具写过文档没有」要按当前工作目录实时算，不能进枚举缓存。
    crate::tools::annotate_doc_state(&b.cwd, &mut tools);
    let disabled: Vec<String> = tools
        .iter()
        .filter(|t| !t.enabled)
        .map(|t| t.id.clone())
        .collect();
    Ok(ToolsListResponse {
        tools,
        disabled,
        mcp_servers: latte_agent_core::tool_docs::mcp_servers(),
    })
}

/// `POST /api/tools/:id/toggle` — 切换工具的启用/禁用状态。
/// 返回切换后的 enabled 值。
pub fn toggle_tool(b: &UiBackend, id: &str, enabled: bool) -> Result<bool, ApiError> {
    let mut store = crate::tools::ToolsStore::new(&b.cwd);
    store
        .set_enabled(id, enabled)
        .map_err(|e| ApiError::internal(format!("toggle tool: {e}")))
}

/// `GET /api/tools/:id/doc` 的返回：工具的模型侧说明 + 编辑所需的一切。
///
/// 模型运行时看到的完整说明 = **注册描述**（`Tool::description`，随 schema
/// 一起下发）+ 可选的**项目/全局文档**（`.latte/tools.d/<id>.md`，由 core 的
/// `tool_docs::effective_description` 渲染模板后追加）。本结构把这份文本按
/// oh-my-pi 的工具文档约定拆成「一句话简介 + 详情」两层：
/// 首行（或首句）是简介，其余是细则。
#[derive(Serialize)]
pub struct ToolDocResponse {
    /// 工具注册名（与 `ToolEntry.id` 对齐，也是 md 的文件名）。
    pub id: String,
    /// UI 展示用短标签。
    pub label: String,
    /// 一句话简介。优先取磁盘文档里的 `<!-- SUMMARY -->`，否则取注册描述的首行/首句。
    pub brief: String,
    /// 注册描述里简介之后的部分（模型总能看到，但不可在面板里编辑）。
    pub builtin_detail: String,
    /// 磁盘文档的 SUMMARY 段原文，可能为空。**编辑缓冲用**，不要直接当简介展示。
    pub summary: String,
    /// 磁盘文档的正文原文（Markdown + 模板，未渲染）。**编辑缓冲用**。
    pub content: String,
    /// 模板按当前上下文渲染后的详情。`content` 里没有 `{{…}}` 时与它相同。
    pub rendered_content: String,
    /// `content` 里是否用到了模板语法。
    pub is_template: bool,
    /// 模板可用的变量名（`{{CWD}}` 之类）。
    pub template_vars: Vec<String>,
    /// 模板可用的布尔开关名（`{{#if has_eval}}` 之类）。
    pub template_flags: Vec<String>,
    /// 是否可编辑保存：始终为 true（写入项目 `.latte/tools.d/<id>.md`）。
    pub editable: bool,
    /// 磁盘文档来源：`"project"` | `"global"` | `"none"`。
    pub source: String,
    /// 磁盘文档路径（`none` 时给出将要写入的相对路径）。
    pub path: String,
    /// 实际命中的文档 id：走别名回退时与 `id` 不同（`mcp_call` → `mcp`）。
    pub matched_id: String,
    /// 完整注册描述（`brief` + `builtin_detail` 的原始形态）。
    pub description: String,
    /// 工具分组（builtin / dynamic / package_alias / mcp）。
    pub kind: String,
    /// 两层（项目/全局）各自的文档落点，项目层在前。UI 据此显示
    /// 「保存到项目 / 保存到全局」以及哪层正在生效——与 models 面板同一套语义。
    pub layers: Vec<ToolDocLayerInfo>,
}

/// 单层文档状态。`exists = false` 时 `path` 是**将要写入**的路径。
#[derive(Debug, Serialize)]
pub struct ToolDocLayerInfo {
    /// `project` | `global`。
    pub layer: String,
    pub exists: bool,
    pub path: String,
    /// 命中的文档 id（别名回退时与工具 id 不同）。
    pub matched_id: String,
    /// 是否是当前生效的那一层（项目层存在时它生效，否则全局层）。
    pub active: bool,
}

/// `PUT /api/tools/:id/doc` 的请求体。
#[derive(Deserialize)]
pub struct PutToolDocRequest {
    /// 简介（Markdown）。
    pub summary: String,
    /// 详情文档（Markdown + 可选模板语法）。
    pub content: String,
    /// 写到哪一层：`project`（默认）| `global`。与 models 的
    /// `update_model` 同名同义——「保存到项目 / 保存到全局」两个按钮共用一条路由。
    #[serde(default)]
    pub target: String,
}

/// `DELETE /api/tools/:id/doc` 的查询参数：删哪一层。
#[derive(Debug, Default, Deserialize)]
pub struct DeleteToolDocQuery {
    /// `project`（默认）| `global`。
    #[serde(default)]
    pub target: String,
}

/// `PUT /api/tools/:id/doc` 的返回。
#[derive(Debug, Serialize)]
pub struct PutToolDocResponse {
    /// 实际写入（或删除）的文件路径。
    pub path: String,
    /// 实际落到哪一层：`project` | `global`。
    pub source: String,
    /// 就地刷新了几个活跃 `ToolManager`（>0 表示进行中的会话已经用上新文档）。
    pub refreshed_managers: usize,
}

/// 校验工具 id 不含路径分隔符/父目录跳出，防止写到 `.latte/tools.d/` 之外。
fn validate_tool_doc_id(id: &str) -> Result<(), ApiError> {
    if id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.contains(std::path::MAIN_SEPARATOR)
    {
        return Err(ApiError::bad_request(format!("非法工具 id: {id:?}")));
    }
    Ok(())
}

/// 在枚举结果里找该工具的 `(kind, description)`；未找到返回 `None`。
async fn lookup_tool_meta(id: &str) -> Option<(String, String)> {
    let tools = crate::tools::enumerate().await.ok()?;
    tools
        .into_iter()
        .find(|t| t.id == id)
        .map(|t| (t.kind, t.description))
}

/// workflow / delegate 的注册描述是**动态生成**的：内嵌当前
/// `.latte/workflows.d` 的可用 workflow 清单 / 当前配置的角色花名册
/// （见 core 的 `register_workflow_tool` / `register_delegate_tool`）。
/// `tools::enumerate` 里只有 `DYNAMIC_TOOL_CATALOG` 的稳定摘要，详情弹层
/// 要显示模型真读到的那份，所以用注册路径上**同一个构造函数**现算，
/// 保证面板与模型侧不漂移。其余工具返回 `None`，沿用枚举目录的描述。
fn dynamic_tool_description(b: &UiBackend, id: &str) -> Option<String> {
    match id {
        "workflow" => Some(latte_agent_core::controller::workflow_tool_hint(&b.cwd)),
        "delegate" => Some(latte_agent_core::controller::delegate_tool_hint(
            &b.merged.read(),
        )),
        _ => None,
    }
}

/// 工具文档的项目相对路径。运行时读的、UI 写的必须是同一个路径，所以直接
/// 用 core 的实现，不在这里另写一份。
fn tool_doc_rel_path(id: &str) -> String {
    latte_agent_core::tool_docs::doc_rel_path(id)
}

/// `GET /api/tools/:id/doc` — 读取工具的模型侧说明。
///
/// 磁盘文档的解析（项目 → 全局 → 别名组）、SUMMARY/DETAILS 标记拆分、模板
/// 渲染全部走 `latte_agent_core::tool_docs`，与运行时下发给模型的是同一套
/// 代码；这里只负责组装 HTTP 响应。
///
/// 注册描述（模型总能看到的那份）拆成 `brief` + `builtin_detail` 一并返回，
/// 这样没写过 md 的工具在面板上也不再是「简介一大段 + 详情空白」。
pub async fn get_tool_doc(b: &UiBackend, id: &str) -> Result<ToolDocResponse, ApiError> {
    use latte_agent_core::tool_docs as docs;
    validate_tool_doc_id(id)?;

    let (kind, description) = lookup_tool_meta(id)
        .await
        .unwrap_or_else(|| ("other".to_string(), String::new()));
    // workflow / delegate：枚举目录里只有稳定摘要，换成模型真读到的
    // 动态注册描述（内嵌当前可用 workflow / 角色清单）。
    let description = dynamic_tool_description(b, id).unwrap_or(description);

    let doc = docs::resolve_doc(&b.cwd, id);
    let (summary, content) = docs::split_doc_markers(&doc.raw);
    // 无标记的 md 整份都算详情（用户没划分简介/详情时不该丢内容）。
    let content = if summary.trim().is_empty() && content.trim().is_empty() {
        doc.raw.trim().to_string()
    } else {
        content.trim().to_string()
    };
    let summary = summary.trim().to_string();

    // 简介优先级：md 里人工写的 SUMMARY → 注册描述的首行/首句。
    let (desc_brief, builtin_detail) = docs::split_brief_and_detail(&description);
    let brief = if summary.is_empty() {
        desc_brief
    } else {
        summary.clone()
    };

    // 模板按「当前进程能看到的全部工具」渲染，给编辑者一个预览。真正下发给
    // 模型时用的是各会话自己的工具集（见 core 的 enrich_registered_tools），
    // 所以这里只是预览，不是最终文本。
    let names: Vec<String> = crate::tools::enumerate()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|t| t.id)
        .collect();
    let mut ctx = docs::TemplateContext::from_tool_names(&b.cwd, &names);
    ctx.set_var("tool", id)
        .set_var("doc_path", doc.path.display().to_string());

    let active_layer = match doc.source {
        docs::DocSource::Global => Some("global"),
        docs::DocSource::Project => Some("project"),
        docs::DocSource::Missing => None,
    };
    let layers = docs::doc_layers(&b.cwd, id)
        .into_iter()
        .map(|state| ToolDocLayerInfo {
            active: Some(state.layer.as_str()) == active_layer,
            layer: state.layer.as_str().to_string(),
            exists: state.exists,
            path: state.path.display().to_string(),
            matched_id: state.matched_id,
        })
        .collect();

    Ok(ToolDocResponse {
        id: id.to_string(),
        layers,
        label: crate::tools::label_for(id),
        brief,
        builtin_detail,
        rendered_content: docs::render_template(&content, &ctx),
        is_template: docs::uses_template_syntax(&content),
        template_vars: ctx.var_names(),
        template_flags: ctx.flag_names(),
        summary,
        content,
        editable: true,
        source: doc.source.as_str().to_string(),
        path: doc.path.display().to_string(),
        matched_id: doc.matched_id,
        description,
        kind,
    })
}

/// `PUT /api/tools/:id/doc` — 写入工具的模型侧 Markdown 文档到
/// `target` 指定的层（项目 `<cwd>/.latte/tools.d/<id>.md` 或全局
/// `$LATTE_HOME/tools.d/<id>.md`），并**就地刷新所有活跃会话的工具描述**。
///
/// 热更新是这里的关键：`refresh_tool_docs()` 把每个还活着的 `ToolManager`
/// 重新 enrich 一遍（`基线描述 + 当前文档` 的纯函数，重复执行不会叠加），
/// 所以改完文档不必新建 session 就能生效。
pub async fn put_tool_doc(
    b: &UiBackend,
    id: &str,
    summary: &str,
    content: &str,
    target: &str,
) -> Result<PutToolDocResponse, ApiError> {
    use latte_agent_core::tool_docs as docs;
    validate_tool_doc_id(id)?;
    let layer = docs::DocLayer::parse(target).ok_or_else(|| {
        ApiError::bad_request(format!("unknown target {target:?}（仅 project / global）"))
    })?;

    let composed = docs::compose_doc(summary, content);
    let path = docs::write_doc_in(&b.cwd, id, layer, &composed)
        .map_err(|e| ApiError::internal(format!("write tool doc {id}: {e}")))?;
    let refreshed = latte_agent_core::controller::refresh_tool_docs();
    Ok(PutToolDocResponse {
        path: path.display().to_string(),
        source: layer.as_str().to_string(),
        refreshed_managers: refreshed,
    })
}

/// `DELETE /api/tools/:id/doc?target=project|global` — 删掉指定层的文档，
/// 并就地刷新活跃会话。删项目层后若全局层还有，运行时自动回落到全局层。
///
/// 文件本来就不存在时按成功处理（幂等）：调用方要的是「这一层最终没有文档」。
/// 层必须由调用方显式给出（默认项目层），不做隐式跨层删除。
pub async fn delete_tool_doc(
    b: &UiBackend,
    id: &str,
    target: &str,
) -> Result<PutToolDocResponse, ApiError> {
    use latte_agent_core::tool_docs as docs;
    validate_tool_doc_id(id)?;
    let layer = docs::DocLayer::parse(target).ok_or_else(|| {
        ApiError::bad_request(format!("unknown target {target:?}（仅 project / global）"))
    })?;

    let path = docs::remove_doc_in(&b.cwd, id, layer)
        .map_err(|e| ApiError::internal(format!("delete tool doc {id}: {e}")))?;
    let refreshed = latte_agent_core::controller::refresh_tool_docs();
    Ok(PutToolDocResponse {
        path: path.display().to_string(),
        source: layer.as_str().to_string(),
        refreshed_managers: refreshed,
    })
}

#[cfg(test)]
mod tool_doc_tests {
    use super::*;

    /// 活跃 `ToolManager` 登记表是进程级全局，两个热更新用例都要独占它
    /// （否则一个用例的 `clear_live_managers()` 会把另一个的登记抹掉，
    /// `refresh_tool_docs()` 返回 0，表现为「文档没热更新」的假失败）。
    static LIVE_MANAGER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 构造一个 cwd 指向临时目录的 backend（工具文档全按 cwd 解析）。
    fn doc_backend(cwd: &Path) -> UiBackend {
        let cfg = AgentConfig::default();
        let resolver =
            latte_agent_core::model_resolver::ModelResolver::from_config(&cfg).expect("resolver");
        UiBackend::new(crate::UiBackendConfig {
            agent_config: cfg,
            model_resolver: resolver,
            role: None,
            tier: None,
            model_id: None,
            cwd: Some(cwd.to_path_buf()),
            agents_config: ".latte/agents.d".into(),
        })
        .expect("backend")
    }

    /// 路径穿越 / 非法 id 必须在触碰文件系统之前被拒。
    #[test]
    fn validate_tool_doc_id_rejects_traversal() {
        assert!(validate_tool_doc_id("read").is_ok());
        assert!(validate_tool_doc_id("doc_graph_scan").is_ok());
        for bad in ["", "../etc/passwd", "a/b", "a\\b", "..", "x/../y"] {
            let err = validate_tool_doc_id(bad).expect_err(&format!("{bad:?} must be rejected"));
            assert_eq!(err.status, 400, "id {bad:?} → 400");
        }
    }

    /// 写入路径必须正好是运行时读的那个相对路径（core 与 UI 共用一个实现）。
    #[test]
    fn write_target_matches_runtime_lookup_path() {
        assert_eq!(tool_doc_rel_path("read"), ".latte/tools.d/read.md");
        assert_eq!(
            tool_doc_rel_path("doc_index"),
            ".latte/tools.d/doc_index.md"
        );
    }

    /// PUT → GET 往返：简介/详情分别落到 SUMMARY/DETAILS 标记里，再读回来
    /// 逐字一致；`brief` 用 md 的简介而不是注册描述。
    #[tokio::test]
    async fn put_then_get_round_trips_summary_and_content() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = doc_backend(tmp.path());

        let saved = put_tool_doc(
            &backend,
            "read",
            "一句话简介。",
            "详情正文\n- 第二行",
            "project",
        )
        .await
        .expect("put");
        assert!(
            saved.path.ends_with(".latte/tools.d/read.md"),
            "{}",
            saved.path
        );

        let doc = get_tool_doc(&backend, "read").await.expect("get");
        assert_eq!(doc.summary, "一句话简介。");
        assert_eq!(doc.content, "详情正文\n- 第二行");
        assert_eq!(doc.brief, "一句话简介。", "简介应该用 md 里写的那句");
        assert_eq!(doc.source, "project");
        assert_eq!(doc.matched_id, "read");
        assert!(!doc.is_template);
        assert_eq!(
            doc.rendered_content, doc.content,
            "非模板时渲染结果 == 原文"
        );

        // 磁盘上确实是带标记的 md（运行时按标记剥离）
        let raw = std::fs::read_to_string(tmp.path().join(".latte/tools.d/read.md")).unwrap();
        assert!(
            raw.contains("<!-- SUMMARY -->") && raw.contains("<!-- DETAILS -->"),
            "{raw}"
        );
    }

    /// 没有 md 时：简介回退到注册描述首句，详情走 `builtin_detail`，
    /// `summary`/`content`（编辑缓冲）保持为空——不能把内置描述灌进编辑器，
    /// 否则一保存就把内置文案复制进 md，运行时变成重复两遍。
    #[tokio::test]
    async fn missing_doc_falls_back_to_registered_description() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = doc_backend(tmp.path());
        crate::tools::set_enumerate_cache(vec![crate::tools::ToolEntry {
            id: "zz_probe".into(),
            label: "Zz Probe".into(),
            kind: "builtin".into(),
            description: "一句话用途。剩下的都是细则，很长很长。".into(),
            brief: "一句话用途。".into(),
            enabled: true,
            has_doc: false,
            doc_source: "none".into(),
            registered_by: None,
        }]);

        let doc = get_tool_doc(&backend, "zz_probe").await.expect("get");
        assert_eq!(doc.source, "none");
        assert_eq!(doc.brief, "一句话用途。");
        assert_eq!(doc.builtin_detail, "剩下的都是细则，很长很长。");
        assert!(
            doc.summary.is_empty() && doc.content.is_empty(),
            "编辑缓冲必须是空的"
        );
        assert!(doc.path.ends_with(".latte/tools.d/zz_probe.md"));
        crate::tools::clear_cache();
    }

    /// workflow / delegate 的注册描述是运行时动态生成的（内嵌当前可用
    /// workflow 清单 / 角色花名册）。详情弹层必须显示这份动态原文，而不是
    /// `DYNAMIC_TOOL_CATALOG` 里的稳定摘要——否则面板上又是「模型看得到、
    /// 面板看不到」。
    #[tokio::test]
    async fn get_tool_doc_shows_dynamic_description_for_workflow_and_delegate() {
        let tmp = tempfile::tempdir().unwrap();
        // 项目层放一个自定义 workflow，动态描述必须把它列出来。
        let dir = tmp.path().join(".latte/workflows.d");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("zz_probe_wf.toml"),
            "name = \"zz_probe_wf\"\nmax_rounds = 1\n\n[[steps]]\nid = \"s1\"\nspeakers = [\"manager\"]\nprompt = \"hi {{topic}}\"\n",
        )
        .unwrap();
        let backend = doc_backend(tmp.path());

        let doc = get_tool_doc(&backend, "workflow")
            .await
            .expect("get workflow");
        assert!(
            doc.description.contains("zz_probe_wf"),
            "workflow 详情没内嵌当前可用清单: {:?}",
            doc.description
        );
        assert!(
            doc.builtin_detail.contains("zz_probe_wf"),
            "清单应在 builtin_detail 里: {:?}",
            doc.builtin_detail
        );
        assert_eq!(doc.brief, "Run a named multi-role workflow.");

        let doc = get_tool_doc(&backend, "delegate")
            .await
            .expect("get delegate");
        assert!(
            doc.description
                .contains("Delegate a subtask to a specialist role"),
            "delegate 详情不是注册路径的动态描述: {:?}",
            doc.description
        );
    }

    /// 无标记的 md（手写、或从 oh-my-pi 那种一份 md 直接拷来的）整份算详情，
    /// 不能因为找不到 DETAILS 标记就当空文档。
    #[tokio::test]
    async fn unmarked_doc_counts_as_detail() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".latte/tools.d");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("bash.md"),
            "<instruction>\n- 直接写的正文\n</instruction>",
        )
        .unwrap();
        let backend = doc_backend(tmp.path());

        let doc = get_tool_doc(&backend, "bash").await.expect("get");
        assert!(doc.summary.is_empty());
        assert!(doc.content.contains("直接写的正文"), "{}", doc.content);
    }

    /// 模板文档：`is_template` 要立起来，`rendered_content` 给出按当前工具集
    /// 渲染后的预览，可用变量/开关一并回给编辑器提示。
    #[tokio::test]
    async fn template_doc_reports_render_preview_and_context() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = doc_backend(tmp.path());
        put_tool_doc(
            &backend,
            "bash",
            "",
            "cwd={{CWD}}\n{{#if has_read}}read 可用{{else}}没有 read{{/if}}",
            "project",
        )
        .await
        .expect("put");

        crate::tools::set_enumerate_cache(vec![crate::tools::ToolEntry {
            id: "read".into(),
            label: "Read".into(),
            kind: "builtin".into(),
            description: "读取文件。".into(),
            brief: "读取文件。".into(),
            enabled: true,
            has_doc: false,
            doc_source: "none".into(),
            registered_by: None,
        }]);
        let doc = get_tool_doc(&backend, "bash").await.expect("get");
        assert!(doc.is_template, "没识别出模板: {}", doc.content);
        assert!(doc.content.contains("{{CWD}}"), "编辑缓冲必须是模板原文");
        assert!(
            doc.rendered_content
                .contains(&tmp.path().display().to_string()),
            "渲染预览没替换 CWD: {}",
            doc.rendered_content
        );
        assert!(
            doc.rendered_content.contains("read 可用"),
            "{}",
            doc.rendered_content
        );
        assert!(
            !doc.rendered_content.contains("没有 read"),
            "{}",
            doc.rendered_content
        );
        assert!(
            doc.template_vars.iter().any(|v| v == "cwd"),
            "{:?}",
            doc.template_vars
        );
        assert!(
            doc.template_flags.iter().any(|f| f == "hasread"),
            "{:?}",
            doc.template_flags
        );
        crate::tools::clear_cache();
    }

    /// 保存后必须把活跃 `ToolManager` 就地刷新掉：这是「不新建 session 也能
    /// 生效」的唯一保证。这里直接建一个真 manager 挂进登记表来验。
    #[tokio::test]
    async fn put_hot_reloads_live_tool_managers() {
        let _serial = LIVE_MANAGER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let backend = doc_backend(tmp.path());
        latte_agent_core::tool_docs::clear_live_managers();

        let tm =
            latte_agent_core::controller::build_tool_manager_at(tmp.path(), &["bash".to_string()])
                .await
                .expect("tool manager");
        let before = tm.get_tool("bash").expect("bash").description;
        assert!(!before.contains("热更新验证段落"));

        let saved = put_tool_doc(&backend, "bash", "", "热更新验证段落", "project")
            .await
            .expect("put");
        assert!(saved.refreshed_managers >= 1, "没刷新任何活跃 manager");
        let after = tm.get_tool("bash").expect("bash").description;
        assert!(
            after.contains("热更新验证段落"),
            "文档没热更新进描述: {after}"
        );

        // 再改一次：只保留新版，不叠加旧版。
        put_tool_doc(&backend, "bash", "", "第二版段落", "project")
            .await
            .expect("put");
        let after2 = tm.get_tool("bash").expect("bash").description;
        assert!(after2.contains("第二版段落"), "{after2}");
        assert!(!after2.contains("热更新验证段落"), "旧文档残留: {after2}");
        latte_agent_core::tool_docs::clear_live_managers();
    }

    /// UI 面板保存压缩参数：写盘 + **推进 resolver 快照**。
    ///
    /// 后者是「点击保存 → 已加载会话下一轮即生效」的关键：运行中的
    /// runner 从 resolver 取压缩参数，若只更新 b.merged（advisor 那条老
    /// 路的做法），已加载 session 要等重开才生效。
    #[tokio::test]
    async fn put_compaction_writes_file_and_hot_reloads() {
        let dir = tempfile::tempdir().expect("tmp");
        let b = doc_backend(dir.path());

        // 保存前：resolver 里是空段（未配置）。
        assert!(b.resolver.compaction_section().is_unset(), "初始应未配置");

        let patch = latte_agent_core::config::CompactionSection {
            enabled: Some(true),
            threshold_ratio: Some(0.66),
            keep_recent_turns: Some(4),
            ..Default::default()
        };
        let st = put_compaction(&b, "project", patch).expect("put ok");

        // 1. 生效值回传给 UI（已应用钳位与优先级）。
        assert!(st.effective.enabled);
        assert_eq!(st.effective.threshold_ratio, 0.66);
        assert_eq!(st.effective.keep_recent_turns, 4);

        // 2. 真的写了项目层文件，且只含给出的键（缺席=未配置）。
        let raw = std::fs::read_to_string(&st.project_file).expect("file written");
        assert!(raw.contains("[compaction]"), "{raw}");
        assert!(raw.contains("threshold_ratio = 0.66"), "{raw}");
        assert!(
            !raw.contains("summary_max_tokens"),
            "未给的键不该写进去: {raw}"
        );

        // 3. **热生效**：resolver 快照已带上新值。
        let live = b.resolver.compaction_section();
        assert_eq!(live.threshold_ratio, Some(0.66), "resolver 必须读到新阈值");
        assert_eq!(live.keep_recent_turns, Some(4));

        // 4. GET 能回读一致的生效值。
        let got = get_compaction(&b);
        assert_eq!(got.effective.threshold_ratio, 0.66);
        assert_eq!(
            got.project.threshold_ratio,
            Some(0.66),
            "project 层声明应回传"
        );
    }

    /// 环境变量接管的字段要显式告知 UI——否则用户在面板改了不生效会以为坏了。
    ///
    /// 只验「映射与上报」这一段：**不设真 env**。`std::env` 是进程级的，
    /// 在这里 set 会漏给并行跑的其它测试（实测污染过
    /// `put_compaction_writes_file_and_hot_reloads` 的生效值断言）。
    /// 「env 覆盖配置段」的生效逻辑由 `compaction::tests::
    /// env_overrides_the_config_section` 覆盖。
    #[tokio::test]
    async fn compaction_state_reports_env_overrides() {
        let dir = tempfile::tempdir().expect("tmp");
        let b = doc_backend(dir.path());

        // 没有任何 env 时不该虚报（否则 UI 会无故标灰所有输入框）。
        let st = get_compaction(&b);
        for (env, field) in COMPACT_ENV_KEYS {
            if std::env::var(env).is_err() {
                assert!(
                    !st.env_overrides.iter().any(|f| f == field),
                    "{env} 未设置却上报了 {field}"
                );
            }
        }
        // 映射表本身要覆盖全部 6 个可配字段——漏一个就会有输入框改了不生效
        // 却没提示。
        assert_eq!(COMPACT_ENV_KEYS.len(), 6, "6 个可配字段都要有对应 env 键");
    }

    /// 删文档同样要热更新：删完模型只应看到内置描述。幂等——文件不在也成功。
    #[tokio::test]
    async fn delete_removes_doc_and_hot_reloads() {
        let _serial = LIVE_MANAGER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let backend = doc_backend(tmp.path());
        latte_agent_core::tool_docs::clear_live_managers();

        let tm =
            latte_agent_core::controller::build_tool_manager_at(tmp.path(), &["bash".to_string()])
                .await
                .expect("tool manager");

        put_tool_doc(&backend, "bash", "", "待删除段落", "project")
            .await
            .expect("put");
        assert!(tm
            .get_tool("bash")
            .unwrap()
            .description
            .contains("待删除段落"));

        let removed = delete_tool_doc(&backend, "bash", "project")
            .await
            .expect("delete");
        assert!(removed.refreshed_managers >= 1);
        assert!(
            !tm.get_tool("bash")
                .unwrap()
                .description
                .contains("待删除段落"),
            "删完还留着: {}",
            tm.get_tool("bash").unwrap().description
        );
        assert!(!tmp.path().join(".latte/tools.d/bash.md").exists());
        let doc = get_tool_doc(&backend, "bash").await.expect("get");
        assert_eq!(doc.source, "none");
        assert!(doc.content.is_empty());

        // 幂等：再删一次不报错
        delete_tool_doc(&backend, "bash", "project")
            .await
            .expect("second delete is idempotent");
        // 非法 id 仍然要被拒（防路径穿越）
        assert_eq!(
            delete_tool_doc(&backend, "../x", "project")
                .await
                .expect_err("must reject")
                .status,
            400
        );
        latte_agent_core::tool_docs::clear_live_managers();
    }

    /// 分层读写要和 models / roles 面板一样：GET 报两层各自的落点，PUT/DELETE
    /// 按 `target` 落到对应文件，项目层覆盖全局层。
    ///
    /// 之前 PUT 恒写项目层——在别的工作目录（或想改全局默认）时，用户点「保存」
    /// 会悄悄新建一份项目文档，而不是改他正在看的那份全局文档。
    #[tokio::test]
    async fn doc_layers_read_and_write_per_layer() {
        let _serial = LIVE_MANAGER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 与 `api::tests` 共用同一把 env 锁（都改 LATTE_HOME）。
        let _env = super::tests::ENV_LOCK.lock();
        let project = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("LATTE_HOME");
        std::env::set_var("LATTE_HOME", global.path());
        let backend = doc_backend(project.path());

        // 1) 两层都空
        let doc = get_tool_doc(&backend, "bash").await.expect("get");
        assert_eq!(doc.source, "none");
        assert_eq!(doc.layers.len(), 2);
        assert_eq!(doc.layers[0].layer, "project");
        assert_eq!(doc.layers[1].layer, "global");
        assert!(!doc.layers.iter().any(|l| l.exists || l.active));

        // 2) 存到全局 → 落在全局目录，GET 报 global 生效
        let saved = put_tool_doc(&backend, "bash", "全局简介", "全局详情", "global")
            .await
            .expect("put global");
        assert_eq!(saved.source, "global");
        assert!(
            saved.path.starts_with(&global.path().display().to_string()),
            "{}",
            saved.path
        );
        let doc = get_tool_doc(&backend, "bash").await.expect("get");
        assert_eq!(doc.source, "global");
        assert_eq!(doc.content, "全局详情");
        assert!(!doc.layers[0].exists, "项目层不该被写");
        assert!(
            doc.layers[1].exists && doc.layers[1].active,
            "{:?}",
            doc.layers
        );

        // 3) 存到项目 → 覆盖全局，两层都在
        let saved = put_tool_doc(&backend, "bash", "项目简介", "项目详情", "project")
            .await
            .expect("put project");
        assert_eq!(saved.source, "project");
        let doc = get_tool_doc(&backend, "bash").await.expect("get");
        assert_eq!(doc.source, "project");
        assert_eq!(doc.content, "项目详情");
        assert!(doc.layers[0].exists && doc.layers[0].active);
        assert!(
            doc.layers[1].exists && !doc.layers[1].active,
            "全局层仍应存在但不生效"
        );

        // 4) 删项目层 → 回落到全局层（不是变成「无文档」）
        let removed = delete_tool_doc(&backend, "bash", "project")
            .await
            .expect("delete project");
        assert_eq!(removed.source, "project");
        let doc = get_tool_doc(&backend, "bash").await.expect("get");
        assert_eq!(doc.source, "global");
        assert_eq!(doc.content, "全局详情");

        // 5) 删全局层 → 彻底没文档
        delete_tool_doc(&backend, "bash", "global")
            .await
            .expect("delete global");
        let doc = get_tool_doc(&backend, "bash").await.expect("get");
        assert_eq!(doc.source, "none");

        // 6) 非法层要报 400，不能悄悄按项目层处理
        assert_eq!(
            put_tool_doc(&backend, "bash", "", "x", "nope")
                .await
                .expect_err("bad target")
                .status,
            400
        );
        assert_eq!(
            delete_tool_doc(&backend, "bash", "nope")
                .await
                .expect_err("bad target")
                .status,
            400
        );
        // 省略 target（老客户端/空串）默认项目层，保持向后兼容
        let saved = put_tool_doc(&backend, "bash", "", "默认层", "")
            .await
            .expect("put default");
        assert_eq!(saved.source, "project");

        match previous {
            Some(value) => std::env::set_var("LATTE_HOME", value),
            None => std::env::remove_var("LATTE_HOME"),
        }
    }
}

// ─── Models（模型 CRUD） ──────────────────────────────────────────
//
// 读源：`UiBackend.merged: Arc<RwLock<AgentConfig>>` —— 由
// `config_layer::load` / `load_cli_like_agent_config` 在 `UiBackend::new`
// 之前已合并完项目 + 全局 catalog（含 `~/.latte/models.d/*.toml` 按厂商
// 拆分的所有 model）。这里直接序列化出去，不再二次扫描磁盘，避免
// `GlobalConfig::load_default` 与本端扫描逻辑出现分歧。
// （历史：早期 UI server 自己扫 `models.d/` 写过一份
// `ModelsState` + `load_dir`，与 `GlobalConfig` 的 [[models]] 数组 / 顶层
// `models:` 语义不一致，导致用户文件存在但 UI 显示"暂无 model"——
// 详见 git log 中那段 `[[models]]` 数组回归测试。）

/// `GET /api/models` 返回：合并后所有 model + 来源 + tier 映射 + 路径提示。
#[derive(Serialize)]
pub struct ModelsListResponse {
    pub models: Vec<ModelWithSource>,
    pub tiers: BTreeMap<String, String>,
    pub project_models_dir: String,
    pub global_models_dir: String,
}

/// 单条 model + 来源标识（用于 UI 区分"项目覆盖"与"全局继承"）。
#[derive(Serialize)]
pub struct ModelWithSource {
    /// composite_key = `provider/model_name`，UI 表里当主键。
    pub key: String,
    /// `"project"` / `"global"`：来自项目 `.latte/models.d/` 还是
    /// 全局 `~/.latte/models.d/`。项目覆盖同名时取 `"project"`。
    pub source: String,
    /// 空字符串表示该 model 只在内存 catalog 里（新加但还没保存）。
    /// UI 用它显示「文件位置」与定位保存目标。
    pub file_path: String,
    /// 透传 ModelDef 全部字段（name / api / provider / ...）。
    #[serde(flatten)]
    pub def: ModelDef,
}

/// PATCH 请求体（partial update）：只把 body 里**出现**的字段合并进已有
/// model，缺省字段保持磁盘/catalog 现值不变 —— 语义对齐 oh-my-pi
/// `writeMCPConfigFile` 的 `{ ...existing, ...updates }` 合并 + 原子写。
/// UI 现在既可以整表提交（改完点保存，所有字段都在），也可以只 PATCH
/// 单个字段（如仅改 `base_url` / `api_key`）而不必回传其它字段。
///
/// `target`: "project"（默认，写到 `<cwd>/.latte/models.d/`）或 "global"
/// （写到 `~/.latte/models.d/`）。两个写盘目录分别对应 UI 上的
/// "保存到项目" / "保存到全局" 两个按钮。
///
/// 说明：可选字段（cost / tier / timeout_secs）只支持“设新值”，不支持通过
/// PATCH 显式清空回 `null`（缺省即保持原值）。需要清空这些字段时走整表
/// 重写：`POST /api/models`。
#[derive(Debug, Default, Deserialize)]
pub struct UpdateModelRequest {
    #[serde(default)]
    pub target: String,
    #[serde(flatten)]
    pub patch: ModelPatch,
}

/// 单个 model 的部分字段补丁：全字段 `Option`，`Some` 覆盖、`None` 保持。
/// 字段名 / alias 与 [`ModelDef`] 一一对应，所以整表提交也能无损落进来。
#[derive(Debug, Default, Deserialize, PartialEq)]
pub struct ModelPatch {
    pub enabled: Option<bool>,
    #[serde(default, alias = "model_name")]
    pub name: Option<String>,
    #[serde(default)]
    pub api: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub supports_thinking: Option<bool>,
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub supports_image_generation: Option<bool>,
    #[serde(default)]
    pub cost_per_million_input: Option<f64>,
    #[serde(default)]
    pub cost_per_million_output: Option<f64>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub response_headers_timeout_secs: Option<u64>,
    #[serde(default)]
    pub first_event_timeout_secs: Option<u64>,
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
}

impl ModelPatch {
    /// 把补丁里 `Some` 的字段合并进 `def`（`None` 字段保持不变）。
    /// 对应 oh-my-pi `{ ...existing, ...updates }`：只覆盖显式给出的键。
    fn apply_to(self, def: &mut ModelDef) {
        if let Some(enabled) = self.enabled {
            def.enabled = enabled;
        }
        if let Some(v) = self.name {
            def.name = v;
        }
        if let Some(v) = self.api {
            def.api = v;
        }
        if let Some(v) = self.provider {
            def.provider = v;
        }
        if let Some(v) = self.base_url {
            def.base_url = v;
        }
        if let Some(v) = self.api_key {
            def.api_key = v;
        }
        if let Some(v) = self.context_window {
            def.context_window = v;
        }
        if let Some(v) = self.max_tokens {
            def.max_tokens = v;
        }
        if let Some(v) = self.supports_thinking {
            def.supports_thinking = v;
        }
        if let Some(v) = self.supports_vision {
            def.supports_vision = v;
        }
        if let Some(v) = self.supports_image_generation {
            def.supports_image_generation = v;
        }
        if let Some(v) = self.cost_per_million_input {
            def.cost_per_million_input = Some(v);
        }
        if let Some(v) = self.cost_per_million_output {
            def.cost_per_million_output = Some(v);
        }
        if let Some(v) = self.tier {
            def.tier = Some(v);
        }
        if let Some(v) = self.response_headers_timeout_secs {
            def.response_headers_timeout_secs = (v > 0).then_some(v);
        }
        if let Some(v) = self.first_event_timeout_secs {
            def.first_event_timeout_secs = (v > 0).then_some(v);
        }
        if let Some(v) = self.idle_timeout_secs {
            def.idle_timeout_secs = (v > 0).then_some(v);
        }
        if let Some(v) = self.timeout_secs {
            def.timeout_secs = Some(v);
        }
    }
}

/// `POST /api/models` 的请求体：新建 model 并写盘。
/// `target`: "project"（默认，写到 `<cwd>/.latte/models.d/`）或 "global"
/// （写到 `~/.latte/models.d/`），与 UpdateModelRequest 语义一致。
#[derive(Deserialize)]
pub struct CreateModelRequest {
    #[serde(default)]
    pub target: String,
    #[serde(flatten)]
    pub def: ModelDef,
}
pub fn list_models(b: &UiBackend) -> Result<ModelsListResponse, ApiError> {
    let cfg = b.merged.read();
    // 项目目录 = `<cwd>/.latte/models.d`，与 cli `chat --models-d` 默认值一致。
    let project_dir = b.cwd.join(".latte/models.d");
    // 合并后的 catalog 已经是项目层合并 + 全局 `~/.latte/models.d/*.toml`
    // 全量按厂商拆分文件（见 `GlobalConfig::load_default`）。这里
    // 再独立扫一次磁盘拿 *实际文件路径* —— `agent_config` 里不带
    // 文件位置信息，只能用 `ModelsState::load` 反查每个 model 实际
    // 落在哪个 .toml 文件里。两个扫描都很小（<10 个文件），开销可
    // 忽略；为了正确性值得做。
    let on_disk = crate::models::ModelsState::load(&project_dir, &global_dir_fallback())
        .map_err(|e| ApiError::internal(format!("scan models.d: {e}")))?;
    // 磁盘上每个 model 文件一条记录（不去重）：同一 `provider/name`
    // 在项目层与全局层各有一个文件时，两条都展示（UI 能区分编辑）。
    // 内存 catalog 里但磁盘上不存在的（catalog 源）追加在末尾。
    let mut seen_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut models: Vec<ModelWithSource> = Vec::new();
    for (key, recs) in &on_disk.entries {
        for (src, path, def) in recs {
            models.push(ModelWithSource {
                key: key.clone(),
                source: source_label(*src).to_string(),
                file_path: path.display().to_string(),
                def: def.clone(),
            });
            seen_keys.insert(key.clone());
        }
    }
    for def in &cfg.models.models {
        let key = if def.name.contains('/') {
            def.name.clone()
        } else {
            format!("{}/{}", def.provider, def.name)
        };
        if seen_keys.contains(&key) {
            continue;
        }
        models.push(ModelWithSource {
            key,
            source: "catalog".to_string(),
            file_path: String::new(),
            def: def.clone(),
        });
    }
    // 稳定排序：provider → name → source → path，保证 UI 下拉框顺序稳定。
    models.sort_by(|a, b| {
        (&a.def.provider, &a.def.name, &a.source, &a.file_path).cmp(&(
            &b.def.provider,
            &b.def.name,
            &b.source,
            &b.file_path,
        ))
    });
    let tiers: BTreeMap<String, String> = cfg
        .models
        .tiers
        .as_ref()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    let global_dir = global_dir_fallback();
    Ok(ModelsListResponse {
        models,
        tiers,
        project_models_dir: project_dir.display().to_string(),
        global_models_dir: global_dir.display().to_string(),
    })
}

/// 全局目录 `<HOME>/.latte/models.d/` 的解析逻辑，集中到这里避免
/// `list_models` 内嵌三层 Option 链。
fn global_dir_fallback() -> PathBuf {
    latte_agent_core::config::ConfigLayer::Global
        .root_dir()
        .map(|d| d.join("models.d"))
        .unwrap_or_else(|| {
            std::env::var("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default()
                .join(".latte/models.d")
        })
}

/// `ModelSource` 枚举 → UI 字符串。`#[serde(rename_all = "snake_case")]` 已经
/// 在 `ModelSource` 上标注，直接 `as_str` 不到；自己手动映射。
fn source_label(s: crate::models::ModelSource) -> &'static str {
    match s {
        crate::models::ModelSource::Project => "project",
        crate::models::ModelSource::Global => "global",
    }
}

/// `PATCH /api/models/:key` —— **部分更新**一个已存在的 model：以 catalog
/// 里的现值为基准，只覆盖补丁里显式给出的字段，再写回磁盘（项目目录
/// 模型/角色配置变更（models 的 create/update/delete/put_toml、roles
/// 的保存/新建/删除/磁盘重载）落盘并更新 `merged` 后调用：把新配置
/// 热替换进共享 `ModelResolver`（代际 +1）。之后新 session、下一个
/// workflow step 分派、下一次 delegate、长存 runner 的 turn 边界
/// 自查都会自动用新配置——无需重启 server。
fn hot_reload_resolver(b: &UiBackend) {
    let cfg = b.merged.read().clone();
    if let Err(e) = b.resolver.reload_from_config(&cfg) {
        eprintln!("[models] reload resolver after config save failed: {e}");
    }
}

/// `<cwd>/.latte/models.d/<provider>__<id>.toml`），同时就地更新内存
/// catalog 让后续 chat 立刻看到新值。
///
/// 合并语义参考 oh-my-pi 的 `updateMCPServer`：先读现有配置，`{ ...existing,
/// ...updates }` 合并，再原子写回（写 `.tmp` 后 `rename`，见
/// [`ModelsState::write_project`]）。
///
/// 只能改**已存在**的 model（不在 catalog 里返回 404）；新建走
/// `POST /api/models`。
///
/// 写入策略：由 request 的 `target` 决定写到项目层还是全局层；在目标层
/// 内优先**写回该 model 实际所在的文件**（例如全局 `glm.toml` 厂商拆分
/// 文件只更新对应条目，保留同文件其它 model），目标层没有此 key 的
/// 文件时才新建 `<provider>__<id>.toml`。见
/// [`ModelsState::write_to_layer`]。旧文件只在全局而 target=project 时，
/// 会落到项目目录，相当于把全局 model 提升到项目层。
pub fn update_model(
    b: &UiBackend,
    key: &str,
    target: &str,
    patch: ModelPatch,
) -> Result<ModelWithSource, ApiError> {
    // target: "project" (默认，写到 `<cwd>/.latte/models.d/`) 或 "global"
    // （写到 `~/.latte/models.d/`，与 GlobalConfig::load_default 同源）。
    // 这两个按钮（保存到项目 / 保存到全局）共用一条路由，目标由 request
    // body 的 `target` 字段决定。先解析 target，磁盘回退时要按层挑基准值。
    let (write_dir, source_label) = match target {
        "global" => (crate::models::ModelsState::global_models_dir(), "global"),
        "project" | "" => (b.cwd.join(".latte/models.d"), "project"),
        other => {
            return Err(ApiError::bad_request(format!(
                "unknown target {:?}（仅 project / global）",
                other
            )));
        }
    };
    if let Some(enabled) = patch.enabled.filter(|v| patch == (ModelPatch { enabled: Some(*v), ..Default::default() })) {
        let mut cfg = b.merged.write();
        let (path, def) = crate::models::ModelsState::set_enabled(&write_dir, key, enabled)
            .map_err(|e| ApiError::bad_request(format!("切换模型状态失败：{e}")))?;
        // A project overlay keeps its own switch. The global exclusion is
        // enforced independently when selecting or dispatching a request.
        let shadowed = source_label == "global" && crate::models::ModelsState::load(
            &b.cwd.join(".latte/models.d"), &write_dir,
        ).is_ok_and(|state| state.entries.get(key).is_some_and(|recs|
            recs.iter().any(|(source, _, _)| *source == crate::models::ModelSource::Project)));
        if !shadowed {
            if let Some(slot) = cfg.models.models.iter_mut().find(|m| m.provider == def.provider && m.name == def.name) {
                slot.enabled = enabled;
            } else {
                cfg.models.models.push(def.clone());
            }
        }
        drop(cfg);
        hot_reload_resolver(b);
        return Ok(ModelWithSource { key: key.to_string(), source: source_label.to_string(),
            file_path: path.display().to_string(), def });
    }
    // 以 catalog 现值为基准（catalog 已是项目层合并 + 全局的最终生效值）。
    // 内存 catalog 是 server 启动/上次保存时的快照，磁盘上后加的文件
    // （如用户手动写的 `~/.latte/models.d/glm.toml`）可能不在里面 ——
    // 此时回退到磁盘扫描（与 `GET /api/models` 列表同源），按目标层
    // 优先取该层的记录作基准。都找不到才 404，让 UI 走 POST 新建。
    let mut def = {
        let cfg = b.merged.read();
        cfg.models
            .models
            .iter()
            .find(|m| format!("{}/{}", m.provider, m.name) == key)
            .cloned()
    };
    if def.is_none() {
        let project_dir = b.cwd.join(".latte/models.d");
        let on_disk = crate::models::ModelsState::load(&project_dir, &global_dir_fallback())
            .map_err(|e| ApiError::internal(format!("scan models.d: {e}")))?;
        let prefer = if source_label == "global" {
            crate::models::ModelSource::Global
        } else {
            crate::models::ModelSource::Project
        };
        def = on_disk.entries.get(key).and_then(|recs| {
            recs.iter()
                .find(|(s, _, _)| *s == prefer)
                .or(recs.first())
                .map(|(_, _, d)| d.clone())
        });
    }
    let mut def = def.ok_or_else(|| {
        ApiError::not_found(format!(
            "model {key:?} 不在 catalog 里；PATCH 只能改已存在的 model，新建请用 POST /api/models"
        ))
    })?;
    // 合并补丁：只覆盖显式给出的字段（None 保持原值）。
    patch.apply_to(&mut def);
    // 合并后再整体校验，保证落盘的一定是一份完整合法的 ModelDef。
    crate::models::validate(&def).map_err(|e| ApiError::bad_request(format!("validate: {e}")))?;
    let new_key = format!("{}/{}", def.provider, def.name);
    if new_key != key {
        return Err(ApiError::bad_request(format!(
            "composite_key 不能改：原 key={key:?}, 新 key={new_key:?}。请用 PATCH 不带改 key，或先 DELETE 再 POST。"
        )));
    }
    // 写盘：优先写回该层里 model 实际所在的文件（如全局 `glm.toml`
    // 厂商拆分文件只更新对应条目）；该层没有此 key 的文件时才新建
    // `<provider>__<id>.toml`。见 [`ModelsState::write_to_layer`]。
    let path = crate::models::ModelsState::write_to_layer(&write_dir, key, &def)
        .map_err(|e| ApiError::internal(format!("write: {e}")))?;
    // 更新内存 catalog：新值覆盖；若原 model 是从其它目录继承来的，
    // 这里也追加进 catalog（写到哪里就在内存里出现一份）。
    {
        let mut cfg = b.merged.write();
        if let Some(slot) = cfg
            .models
            .models
            .iter_mut()
            .find(|m| format!("{}/{}", m.provider, m.name) == key)
        {
            *slot = def.clone();
        } else {
            cfg.models.models.push(def.clone());
        }
    }
    hot_reload_resolver(b);
    Ok(ModelWithSource {
        key: key.to_string(),
        source: source_label.to_string(),
        file_path: path.display().to_string(),
        def,
    })
}

/// `DELETE /api/models/:key?source=project|global` — 删除 model 文件并从
/// 内存 catalog 移除。
///
/// `source` 精确指定删除哪一层：同一 `provider/name` 在项目层与全局层
/// 可能各有一个文件（同名多条），只删指定层的那份，另一层保留。
/// 缺省时向后兼容旧行为：项目目录优先，只删项目层（不碰全局）——
/// 全局模型如果项目层没有同名文件，则删全局那份。
pub fn delete_model(b: &UiBackend, key: &str, source: Option<&str>) -> Result<(), ApiError> {
    let project_dir = b.cwd.join(".latte/models.d");
    let global_dir = crate::models::ModelsState::global_models_dir();
    // 按 source 精确删一层；source 缺失时兼容旧语义：
    // 先试项目，项目没有同名文件再试全局。
    let mut deleted_project = false;
    let mut deleted_global = false;
    match source {
        Some("project") => {
            deleted_project = crate::models::ModelsState::delete_project(&project_dir, key)
                .map_err(|e| ApiError::internal(format!("delete project model: {e}")))?;
        }
        Some("global") => {
            deleted_global = crate::models::ModelsState::delete_project(&global_dir, key)
                .map_err(|e| ApiError::internal(format!("delete global model: {e}")))?;
        }
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown source {:?}（仅 project / global）",
                other
            )));
        }
        None => {
            deleted_project = crate::models::ModelsState::delete_project(&project_dir, key)
                .map_err(|e| ApiError::internal(format!("delete project model: {e}")))?;
            if !deleted_project {
                deleted_global = crate::models::ModelsState::delete_project(&global_dir, key)
                    .map_err(|e| ApiError::internal(format!("delete global model: {e}")))?;
            }
        }
    }
    if !deleted_project && !deleted_global {
        return Err(ApiError::not_found(format!("model {key:?} not found")));
    }
    // 从内存 catalog 移除：删项目层时移除 catalog 里的同名条目（项目层
    // 是覆盖源，删掉后该 key 不应再以项目配置存在）；删全局层且项目层
    // 无同名文件时同样移除。同名多条的其余记录（另一层文件）不在此
    // 处处理 —— 磁盘扫描（`list_models` 的 entries）会如实反映剩余文件。
    {
        let mut cfg = b.merged.write();
        cfg.models
            .models
            .retain(|m| format!("{}/{}", m.provider, m.name) != key);
    }
    hot_reload_resolver(b);
    Ok(())
}

/// `POST /api/models` — 创建新 model，写盘到项目或全局目录并加入内存 catalog。
/// 同名 key 已存在时覆盖旧值（与 update_model 的 append-or-overwrite 语义一致）。
pub fn create_model(b: &UiBackend, req: CreateModelRequest) -> Result<ModelWithSource, ApiError> {
    crate::models::validate(&req.def)
        .map_err(|e| ApiError::bad_request(format!("validate: {e}")))?;
    let key = format!("{}/{}", req.def.provider, req.def.name);
    let (write_dir, src_label) = match req.target.as_str() {
        "global" => (crate::models::ModelsState::global_models_dir(), "global"),
        "project" | "" => (b.cwd.join(".latte/models.d"), "project"),
        other => {
            return Err(ApiError::bad_request(format!(
                "unknown target {:?}（仅 project / global）",
                other
            )));
        }
    };
    // 写盘：与 update_model 一致 —— 该层已有包含此 key 的文件就原地
    // 更新，否则新建 `<provider>__<id>.toml`。
    let path = crate::models::ModelsState::write_to_layer(&write_dir, &key, &req.def)
        .map_err(|e| ApiError::internal(format!("write: {e}")))?;
    // 加入内存 catalog：同名 key 覆盖；不存在则追加。
    {
        let mut cfg = b.merged.write();
        if let Some(slot) = cfg
            .models
            .models
            .iter_mut()
            .find(|m| format!("{}/{}", m.provider, m.name) == key)
        {
            *slot = req.def.clone();
        } else {
            cfg.models.models.push(req.def.clone());
        }
    }
    hot_reload_resolver(b);
    Ok(ModelWithSource {
        key,
        source: src_label.to_string(),
        file_path: path.display().to_string(),
        def: req.def,
    })
}

#[cfg(test)]
mod list_models_tests {

    #[test]
    fn key_shape_is_provider_over_id() {
        // 不构造 UiBackend，直接验证 key 格式化逻辑：
        //   - id 含 `/` 时直接当 key（兼容 anthropic/claude-opus-... 这种预分割 id）
        //   - 否则补 `provider/id`
        let id_with_slash = "anthropic/claude-opus-4-20250514";
        let id_plain = "deepseek-v4-pro";
        let provider = "deepseek";

        let k1 = if id_with_slash.contains('/') {
            id_with_slash.to_string()
        } else {
            format!("{provider}/{id_with_slash}")
        };
        assert_eq!(k1, "anthropic/claude-opus-4-20250514");

        let k2 = if id_plain.contains('/') {
            id_plain.to_string()
        } else {
            format!("{provider}/{id_plain}")
        };
        assert_eq!(k2, "deepseek/deepseek-v4-pro");
    }
}

#[cfg(test)]
mod model_patch_tests {
    use super::*;

    fn base_def() -> ModelDef {
        ModelDef {
            name: "gpt-4o".into(),
            api: "openai".into(),
            provider: "openai".into(),
            base_url: "https://api.openai.com".into(),
            api_key: "sk-old".into(),
            context_window: 128_000,
            max_tokens: 4096,
            omit_max_tokens: false,
            max_tokens_field: Default::default(),
            prompt_cache: false,
            prompt_cache_key: None,
            supports_thinking: false,
            supports_vision: true,
            supports_image_generation: false,
            cost_per_million_input: Some(2.5),
            cost_per_million_output: Some(10.0),
            tier: Some("standard".into()),
            enabled: true,
            retry_policy: Default::default(),
            timeout_secs: Some(60),
            response_headers_timeout_secs: None,
            first_event_timeout_secs: None,
            idle_timeout_secs: None,
        }
    }

    #[test]
    fn patch_only_touches_present_fields() {
        // 只 PATCH base_url + api_key，其它字段必须原样保留。
        let mut def = base_def();
        let patch = ModelPatch {
            base_url: Some("https://proxy.local".into()),
            api_key: Some("sk-new".into()),
            ..Default::default()
        };
        patch.apply_to(&mut def);

        assert_eq!(def.base_url, "https://proxy.local");
        assert_eq!(def.api_key, "sk-new");
        // 未提及的字段保持不变。
        assert_eq!(def.name, "gpt-4o");
        assert_eq!(def.context_window, 128_000);
        assert_eq!(def.max_tokens, 4096);
        assert_eq!(def.supports_vision, true);
        assert_eq!(def.cost_per_million_input, Some(2.5));
        assert_eq!(def.tier.as_deref(), Some("standard"));
        assert_eq!(def.timeout_secs, Some(60));
    }

    #[test]
    fn empty_patch_is_a_noop() {
        let mut def = base_def();
        let before = def.clone();
        ModelPatch::default().apply_to(&mut def);
        assert_eq!(def.base_url, before.base_url);
        assert_eq!(def.api_key, before.api_key);
        assert_eq!(def.timeout_secs, before.timeout_secs);
    }

    #[test]
    fn full_form_submit_deserializes_via_flatten() {
        // 整表提交（所有字段 + target）必须仍能落进 UpdateModelRequest。
        let json = serde_json::json!({
            "target": "project",
            "model_name": "gpt-4o",
            "api": "openai",
            "provider": "openai",
            "base_url": "https://api.openai.com",
            "api_key": "sk-x",
            "context_window": 128000,
            "max_tokens": 4096,
            "supports_vision": true,
            "tier": "standard",
            "timeout_secs": 90,
            "response_headers_timeout_secs": 30,
            "first_event_timeout_secs": 60,
            "idle_timeout_secs": 120
        });
        let req: UpdateModelRequest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(req.target, "project");
        // `model_name` alias 落到 name。
        assert_eq!(req.patch.name.as_deref(), Some("gpt-4o"));
        assert_eq!(req.patch.timeout_secs, Some(90));

        // 应用到一个 base，验证整表提交等价于全字段覆盖。
        let mut def = base_def();
        def.name = "old".into();
        req.patch.apply_to(&mut def);
        assert_eq!(def.name, "gpt-4o");
        assert_eq!(def.timeout_secs, Some(90));
        assert_eq!(def.response_headers_timeout_secs, Some(30));
        assert_eq!(def.first_event_timeout_secs, Some(60));
        assert_eq!(def.idle_timeout_secs, Some(120));
        let clear: ModelPatch = serde_json::from_value(serde_json::json!({"idle_timeout_secs":0})).unwrap();
        clear.apply_to(&mut def);
        assert_eq!(def.idle_timeout_secs, None);
        assert_eq!(def.response_headers_timeout_secs, Some(30));
    }

    #[test]
    fn partial_patch_body_only_has_changed_field() {
        // 真·partial：body 里只有一个字段。
        let json = serde_json::json!({ "base_url": "https://only.this" });
        let req: UpdateModelRequest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(req.target, ""); // 缺省 target
        assert_eq!(req.patch.base_url.as_deref(), Some("https://only.this"));
        assert!(req.patch.api_key.is_none());
        assert!(req.patch.name.is_none());
    }
}

/// `GET /api/roles/:id/toml` — 读取角色 TOML 源文件原始内容。
/// 路径走 [`resolve_role_toml_path`]：项目层有该角色读项目文件，否则读全局文件。
pub fn get_role_toml(b: &UiBackend, role_id: &str) -> Result<String, ApiError> {
    let project_dir = agents_config_dir(&b.cwd, &b.agents_config);
    let (path, _) = resolve_role_toml_path(&project_dir, &global_agents_dir(), role_id);
    if !path.exists() {
        return Err(ApiError::not_found(format!(
            "role {role_id:?} toml not found (looked at {})",
            path.display()
        )));
    }
    std::fs::read_to_string(&path)
        .map_err(|e| ApiError::internal(format!("read {}: {e}", path.display())))
}

/// `PUT /api/roles/:id/toml` — 直接写入角色 TOML 源文件原始内容。
/// 写入后更新内存中的 merged 配置，使新 session 生效。
pub fn put_role_toml(b: &UiBackend, role_id: &str, raw: &str) -> Result<(), ApiError> {
    // 1. 校验 TOML 可解析
    let doc: toml_edit::DocumentMut = raw
        .parse()
        .map_err(|e| ApiError::bad_request(format!("TOML 解析失败: {e}")))?;
    // 校验存在 [roles.<id>] 节
    let role_table = doc
        .get("roles")
        .and_then(|r| r.get(role_id))
        .and_then(|r| r.as_table())
        .ok_or_else(|| ApiError::bad_request(format!("TOML 中缺少 [roles.{role_id}] 节")))?;
    // 可选：校验 id 字段匹配
    if let Some(v) = role_table.get("id") {
        if v.as_str() != Some(role_id) {
            return Err(ApiError::bad_request(format!(
                "TOML 中 id 字段为 {:?}，与请求角色 {role_id:?} 不匹配",
                v.as_str().unwrap_or("?"),
            )));
        }
    }

    // 2. 确定写入路径（与 GET / 表单保存共用同一套有效路径解析）
    let project_dir = agents_config_dir(&b.cwd, &b.agents_config);
    let (path, _) = resolve_role_toml_path(&project_dir, &global_agents_dir(), role_id);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| ApiError::internal(format!("create {}: {e}", dir.display())))?;
    }
    std::fs::write(&path, raw)
        .map_err(|e| ApiError::internal(format!("write {}: {e}", path.display())))?;

    let file_cfg = latte_agent_core::config::AgentConfig::load(
        path.to_str()
            .ok_or_else(|| ApiError::internal("path not UTF-8".to_string()))?,
    )
    .map_err(|e| ApiError::internal(format!("reload {role_id}: {e}")))?;
    if let Some(tpl) = file_cfg.roles.into_iter().next().map(|(_, v)| v) {
        let mut cfg = b.merged.write();
        cfg.roles.insert(role_id.to_string(), tpl);
    } else {
        return Err(ApiError::bad_request(format!(
            "TOML 中未找到角色 {role_id:?}"
        )));
    }
    hot_reload_resolver(b);
    Ok(())
}

// ─── Advisor 全局开关 ────────────────────────────────────────────

/// `GET /api/advisor` 的响应形状（PUT 复用同一形状回传最新状态）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct AdvisorState {
    /// 生效值（project 层显式声明优先于全局层文件）。
    pub enabled: bool,
    /// project 层 `[advisor]` 显式声明的值。Some 时全局开关被它
    /// 覆盖——UI 据此提示「本项目的配置覆盖了全局开关」。
    pub project_override: Option<bool>,
    /// 全局开关的持久化文件（PUT 的写入目标）。
    pub file: String,
}

/// project 层 `[advisor] enabled` 显式声明（未声明/不可读 → None）。
fn project_advisor_override(b: &UiBackend) -> Option<bool> {
    let raw = std::path::PathBuf::from(&b.agents_config);
    let p = if b.agents_config.trim().is_empty() {
        b.cwd.join(".latte/agents.d")
    } else if raw.is_absolute() {
        raw
    } else {
        b.cwd.join(raw)
    };
    latte_agent_core::config::AgentConfig::load(p.to_str()?)
        .ok()
        .and_then(|c| c.advisor.enabled)
}

/// `GET /api/advisor` — advisor 全局开关状态。
pub fn get_advisor(b: &UiBackend) -> AdvisorState {
    AdvisorState {
        enabled: b.merged.read().advisor.enabled(),
        project_override: project_advisor_override(b),
        file: global_agents_dir()
            .join("advisor.toml")
            .to_string_lossy()
            .into_owned(),
    }
}

/// `PUT /api/advisor` — 写全局层 `agents.d/advisor.toml` 并更新内存
/// merged：新 session 立即生效，无需重启 server。project 层有显式
/// 声明时生效值仍以 project 为准（经 project_override 回传给 UI）。
pub fn put_advisor(b: &UiBackend, enabled: bool) -> Result<AdvisorState, ApiError> {
    let path = global_agents_dir().join("advisor.toml");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| ApiError::internal(format!("create {}: {e}", dir.display())))?;
    }
    let raw = format!(
        "# advisor 全局开关（UI 设置面板写入）。\n\
         # 关闭后：事件流 monitor、D5/D6 产出门禁、delegate 返回审查\n\
         # （含 workflow 审查重做）全部停用。项目层 .latte/agents*.toml\n\
         # 如另有 [advisor] 声明，以项目层为准。\n\
         [advisor]\n\
         enabled = {enabled}\n"
    );
    std::fs::write(&path, raw)
        .map_err(|e| ApiError::internal(format!("write {}: {e}", path.display())))?;
    let project_override = project_advisor_override(b);
    let effective = project_override.unwrap_or(enabled);
    b.merged.write().advisor.enabled = Some(effective);
    Ok(AdvisorState {
        enabled: effective,
        project_override,
        file: path.to_string_lossy().into_owned(),
    })
}

// ─── 自动上下文压缩设置面板 ──────────────────────────────────────

/// `GET /api/compaction` 返回：当前**生效**的压缩参数 + 各层原始声明 +
/// 两个可写文件路径。
///
/// 生效值经 `CompactionPolicy::resolve` 算出（env > project > global >
/// 默认），所以 UI 显示的就是引擎真正会用的数——而不是某一层的原始声明。
/// `env_overrides` 列出被环境变量接管的字段：那些字段在 UI 上改了也不会
/// 生效（env 优先级最高），必须显式告知，否则用户会以为面板坏了。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CompactionState {
    /// 生效值（env > project > global > 默认）。
    pub effective: CompactionEffective,
    /// project 层 `[compaction]` 的原始声明（未声明 → 全 null）。
    pub project: latte_agent_core::config::CompactionSection,
    /// global 层 `[compaction]` 的原始声明。
    pub global: latte_agent_core::config::CompactionSection,
    /// 被环境变量接管的字段名——UI 上改这些不会生效，要标灰并提示。
    pub env_overrides: Vec<String>,
    /// project 层写入目标。
    pub project_file: String,
    /// global 层写入目标。
    pub global_file: String,
}

/// 生效参数的扁平投影（给 UI 直接渲染，不必自己算优先级）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CompactionEffective {
    pub enabled: bool,
    pub threshold_ratio: f64,
    pub keep_recent_turns: usize,
    pub summary_max_tokens: u32,
    pub max_passes: u8,
    pub sections: Vec<String>,
}

/// 环境变量名 → 它接管的字段名。UI 用来标灰那些改了也不生效的输入框。
const COMPACT_ENV_KEYS: &[(&str, &str)] = &[
    ("LATTE_AGENT_AUTO_COMPACT", "enabled"),
    ("LATTE_AGENT_COMPACT_THRESHOLD_RATIO", "threshold_ratio"),
    ("LATTE_AGENT_COMPACT_KEEP_RECENT_TURNS", "keep_recent_turns"),
    (
        "LATTE_AGENT_COMPACT_SUMMARY_MAX_TOKENS",
        "summary_max_tokens",
    ),
    ("LATTE_AGENT_COMPACT_MAX_PASSES", "max_passes"),
    ("LATTE_AGENT_COMPACT_SECTIONS", "sections"),
];

fn compaction_env_overrides() -> Vec<String> {
    COMPACT_ENV_KEYS
        .iter()
        .filter(|(env, _)| std::env::var(env).is_ok())
        .map(|(_, field)| (*field).to_string())
        .collect()
}

/// 读某一层 agents 配置目录里的 `[compaction]` 声明。
fn compaction_section_at(dir: &std::path::Path) -> latte_agent_core::config::CompactionSection {
    dir.to_str()
        .and_then(|p| latte_agent_core::config::AgentConfig::load(p).ok())
        .map(|c| c.compaction)
        .unwrap_or_default()
}

/// project 层 agents 配置目录（与 `project_advisor_override` 同款解析）。
fn project_agents_dir_of(b: &UiBackend) -> std::path::PathBuf {
    let raw = std::path::PathBuf::from(&b.agents_config);
    if b.agents_config.trim().is_empty() {
        b.cwd.join(".latte/agents.d")
    } else if raw.is_absolute() {
        raw
    } else {
        b.cwd.join(raw)
    }
}

/// `GET /api/compaction` — 当前生效的压缩参数与各层声明。
pub fn get_compaction(b: &UiBackend) -> CompactionState {
    let project_dir = project_agents_dir_of(b);
    let global_dir = global_agents_dir();
    let project = compaction_section_at(&project_dir);
    let global = compaction_section_at(&global_dir);

    // 生效值以内存 merged 为准（它已经过分层合并），再让 resolve 应用
    // env 覆盖与钳位——与引擎运行时走的是同一条路。
    let merged = b.merged.read().compaction.clone();
    let policy = latte_agent_core::compaction::CompactionPolicy::resolve(&merged);
    let sections = latte_agent_core::compaction::resolve_template_sections(&merged)
        .into_iter()
        .map(|(t, _)| t)
        .collect();

    CompactionState {
        effective: CompactionEffective {
            enabled: policy.enabled,
            threshold_ratio: policy.threshold_ratio,
            keep_recent_turns: policy.keep_recent_turns,
            summary_max_tokens: policy.summary_max_tokens,
            max_passes: policy.max_passes,
            sections,
        },
        project,
        global,
        env_overrides: compaction_env_overrides(),
        project_file: project_dir
            .join("compaction.toml")
            .to_string_lossy()
            .into_owned(),
        global_file: global_dir
            .join("compaction.toml")
            .to_string_lossy()
            .into_owned(),
    }
}

/// `PUT /api/compaction` — 把 `[compaction]` 写到指定层并**立刻热生效**。
///
/// 与 `put_advisor` 的关键差别：那条只更新 `b.merged`（新 session 才生效），
/// 这里额外调 [`hot_reload_resolver`] 把新值推进 `ModelResolver` 快照——
/// 运行中的 runner 从 resolver 取压缩参数，所以**已加载的会话下一轮就用
/// 新值**，不必重开 session。
///
/// `target`: `"project"`（默认）写 `<cwd>/.latte/agents.d/compaction.toml`；
/// `"global"` 写 `~/.latte/agents.d/compaction.toml`。
pub fn put_compaction(
    b: &UiBackend,
    target: &str,
    patch: latte_agent_core::config::CompactionSection,
) -> Result<CompactionState, ApiError> {
    let dir = if target == "global" {
        global_agents_dir()
    } else {
        project_agents_dir_of(b)
    };
    std::fs::create_dir_all(&dir)
        .map_err(|e| ApiError::internal(format!("create {}: {e}", dir.display())))?;
    let path = dir.join("compaction.toml");

    // 只写用户给了的字段：TOML 里缺席 = 未配置 = 交给下层/默认，这正是
    // `Option` 分层语义。全部为空时写一个只有段头的文件（等于整段未配置）。
    let mut body = String::from(
        "# 自动上下文压缩参数（UI 设置面板写入）。\n\
         # 缺席的键 = 未配置，交给下层（global）或内置默认。\n\
         # 优先级：环境变量 > 项目配置 > 全局配置 > 内置默认。\n\
         [compaction]\n",
    );
    if let Some(v) = patch.enabled {
        body.push_str(&format!("enabled = {v}\n"));
    }
    if let Some(v) = patch.threshold_ratio {
        body.push_str(&format!("threshold_ratio = {v}\n"));
    }
    if let Some(v) = patch.keep_recent_turns {
        body.push_str(&format!("keep_recent_turns = {v}\n"));
    }
    if let Some(v) = patch.summary_max_tokens {
        body.push_str(&format!("summary_max_tokens = {v}\n"));
    }
    if let Some(v) = patch.max_passes {
        body.push_str(&format!("max_passes = {v}\n"));
    }
    if let Some(list) = patch.sections.as_ref() {
        if !list.is_empty() {
            let joined = list
                .iter()
                .map(|s| format!("{:?}", s))
                .collect::<Vec<_>>()
                .join(", ");
            body.push_str(&format!("sections = [{joined}]\n"));
        }
    }
    std::fs::write(&path, body)
        .map_err(|e| ApiError::internal(format!("write {}: {e}", path.display())))?;

    // 内存 merged 更新。
    //
    // 这里直接用刚写入的 patch，而不是"再从磁盘把两层读回来合并"——后者
    // 依赖 `agents_config` 指向的目录与写入目录一致，测试与自定义配置路径
    // 下并不总成立（实测：写 project 成功但重读拿到空段，生效值退回默认）。
    // 写 project 层时它就是最高优先级；写 global 层时，project 层若另有
    // 声明则仍以 project 为准，所以只在 project 未配置时采用本次 global。
    {
        let project_now = compaction_section_at(&project_agents_dir_of(b));
        let effective_section = if target == "global" {
            if project_now.is_unset() {
                patch.clone()
            } else {
                project_now
            }
        } else {
            patch.clone()
        };
        b.merged.write().compaction = effective_section;
    }
    // 关键：推进 resolver 快照，让**已加载的会话**下一轮就读到新值。
    hot_reload_resolver(b);

    Ok(get_compaction(b))
}

// ─── Models TOML 源文件编辑 ──────────────────────────────────────

/// `GET /api/models/:key/toml` — 读取模型 TOML 源文件原始内容。
/// 路径复用 `list_models` 中的 `ModelsState::load` 扫描结果，先找到
/// 文件路径再读取。只在内存中（catalog）未落盘的 model 返回 404。
pub fn get_model_toml(b: &UiBackend, key: &str) -> Result<String, ApiError> {
    let project_dir = b.cwd.join(".latte/models.d");
    let global_dir = global_dir_fallback();
    let on_disk = crate::models::ModelsState::load(&project_dir, &global_dir)
        .map_err(|e| ApiError::internal(format!("scan models.d: {e}")))?;
    let path = on_disk.paths.get(key).cloned().unwrap_or_default();
    if path.as_os_str().is_empty() || !path.exists() {
        return Err(ApiError::not_found(format!(
            "model {key:?} toml not found on disk"
        )));
    }
    std::fs::read_to_string(&path)
        .map_err(|e| ApiError::internal(format!("read {}: {e}", path.display())))
}

/// `PUT /api/models/:key/toml` — 直接写入模型 TOML 源文件原始内容。
/// 先校验 TOML 可解析且 key 匹配，然后写回原文件并更新内存 catalog。
pub fn put_model_toml(b: &UiBackend, key: &str, raw: &str) -> Result<(), ApiError> {
    // 1. 校验 TOML 可解析，且 provider/name 与请求 key 匹配
    let _doc: toml_edit::DocumentMut = raw
        .parse()
        .map_err(|e| ApiError::bad_request(format!("TOML 解析失败: {e}")))?;
    let def: ModelDef = toml::from_str(raw)
        .map_err(|e| ApiError::bad_request(format!("TOML 不是合法的 ModelDef: {e}")))?;
    let file_key = format!("{}/{}", def.provider, def.name);
    if file_key != key {
        return Err(ApiError::bad_request(format!(
            "TOML 中的 provider/name ({file_key:?}) 与请求 key ({key:?}) 不匹配"
        )));
    }

    // 2. 找到当前 model 文件路径
    let project_dir = b.cwd.join(".latte/models.d");
    let global_dir = global_dir_fallback();
    let on_disk = crate::models::ModelsState::load(&project_dir, &global_dir)
        .map_err(|e| ApiError::internal(format!("scan models.d: {e}")))?;
    let path = on_disk.paths.get(key).cloned().unwrap_or_default();
    if path.as_os_str().is_empty() || !path.exists() {
        return Err(ApiError::not_found(format!(
            "model {key:?} toml not found on disk"
        )));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| ApiError::internal(format!("create {}: {e}", dir.display())))?;
    }
    std::fs::write(&path, raw)
        .map_err(|e| ApiError::internal(format!("write {}: {e}", path.display())))?;

    // 3. 更新内存 catalog
    {
        let mut cfg = b.merged.write();
        if let Some(slot) = cfg
            .models
            .models
            .iter_mut()
            .find(|m| format!("{}/{}", m.provider, m.name) == key)
        {
            *slot = def;
        } else {
            cfg.models.models.push(def);
        }
    }
    hot_reload_resolver(b);
    Ok(())
}

#[cfg(test)]
mod workflow_resume_tests {
    use super::*;
    use crate::tasks::TaskRun;

    /// 与 tasks.rs 测试同款：临时 cwd + 默认空配置构造 UiBackend。
    fn make_backend(dir: &std::path::Path) -> UiBackend {
        make_backend_with_config(dir, latte_agent_core::AgentConfig::default())
    }

    fn make_backend_with_config(dir: &std::path::Path, cfg: latte_agent_core::AgentConfig) -> UiBackend {
        let resolver = latte_agent_core::ModelResolver::from_config(&cfg).expect("resolver");
        UiBackend::new(crate::UiBackendConfig {
            agent_config: cfg,
            model_resolver: resolver,
            role: None,
            tier: None,
            model_id: None,
            cwd: Some(dir.to_path_buf()),
            agents_config: ".latte/agents.d".into(),
        })
        .expect("backend")
    }

    /// 建一个 session 并插进 backend 的 session map，返回 session_id。
    async fn add_session(b: &UiBackend, sid: &str) -> String {
        let h = crate::sessions::create_session_handle(
            sid.into(),
            "manager",
            &b.merged,
            &b.resolver,
            &b.cwd,
            None, // agent_cwd：测试会话不隔离
            None,
            None,
            &b.subsession_store,
        )
        .await
        .expect("session handle");
        b.sessions.write().insert(sid.to_string(), Arc::new(h));
        sid.to_string()
    }

    /// 写一份合法 checkpoint（meta + 一个已完成 step）到
    /// `<cwd>/.latte/workflow-runs/<wf_id>.jsonl`。
    fn write_checkpoint(cwd: &std::path::Path, wf_id: &str, workflow_name: &str) {
        let dir = cwd.join(".latte/workflow-runs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{wf_id}.jsonl")),
            format!(
                "{{\"type\":\"meta\",\"wf_id\":\"{wf_id}\",\"workflow_name\":\"{workflow_name}\",\"topic\":\"t\",\"started_at\":1}}\n\
                 {{\"type\":\"step\",\"wf_id\":\"{wf_id}\",\"workflow_name\":\"{workflow_name}\",\"topic\":\"t\",\"step_id\":\"s1\",\"output_key\":\"o1\",\"output\":\"done\",\"finished_at\":2}}\n"
            ),
        )
        .unwrap();
    }

    /// 写一份最小 workflow 定义到 `<cwd>/.latte/workflows.d/<name>.toml`。
    fn write_workflow(cwd: &std::path::Path, name: &str) {
        let dir = cwd.join(".latte/workflows.d");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{name}.toml")),
            format!(
                "name = \"{name}\"\nmax_rounds = 1\n\n[[steps]]\nid = \"s1\"\nspeakers = [\"manager\"]\nprompt = \"hi {{{{topic}}}}\"\n"
            ),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn delegate_restart_prompt_is_scoped_and_abort_survives_reload() {
        let cwd = tempfile::tempdir().unwrap();
        let backend = make_backend(cwd.path());
        let sid = add_session(&backend, "ui-delegate-replay").await;
        let other = add_session(&backend, "ui-delegate-other").await;
        let sub_id = "reviewer-12345";
        let choice_id = format!("delegate-resume-{sub_id}-0");
        let dir = cwd.path().join(".latte/workflow-runs/delegates").join(&sid);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{sub_id}.json")),
            serde_json::to_vec(&serde_json::json!({
                "session_id": sid, "sub_id": sub_id, "role_id": "reviewer",
                "task": "Review the local report", "fingerprint": [],
                "attempt": 0, "state": "running",
            })).unwrap(),
        ).unwrap();

        let pending = pending_dialog_events_json(&backend, &sid).await.unwrap();
        assert!(pending.iter().any(|event| event["choice_id"] == choice_id
            && event["layout"] == "delegate-timeout"));
        assert!(pending_dialog_events_json(&backend, &other).await.unwrap().is_empty());
        assert!(matches!(
            deliver_session_choice_answer(&backend, Some(&other), &choice_id, None, "abort".into()).await,
            ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 404, .. })
        ));
        assert!(matches!(
            deliver_session_choice_answer(&backend, Some(&sid), &choice_id, None, "abort".into()).await,
            ChoiceAnswerOutcome::DeliveredLive
        ));
        drop(backend);

        let backend = make_backend(cwd.path());
        add_session(&backend, &sid).await;
        assert!(pending_dialog_events_json(&backend, &sid).await.unwrap().is_empty());
        assert!(matches!(
            deliver_session_choice_answer(&backend, Some(&sid), &choice_id, None, "continue".into()).await,
            ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 404, .. })
        ));
    }

    #[tokio::test]
    async fn dismissing_same_prompt_id_is_scoped_in_memory_and_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let id = "shared-role-prompt";
        let a = add_session(&b, "ui-prompt-a").await;
        let other = add_session(&b, "ui-prompt-b").await;
        for sid in [&a, &other] {
            let tx = session_event_sender(&b, sid).await.unwrap();
            let event = ChatEvent::ChoiceRequested {
                choice_id: id.into(), role_id: "manager".into(), question: sid.clone(),
                multi: false, layout: String::new(), allow_upload: false, wait: false,
                options: vec![], document_path: String::new(), document_markdown: String::new(),
                questions: vec![],
            };
            latte_agent_core::choice::register_prompt(id, event, tx, Some((dir.path(), sid)));
        }
        let peer = session_event_sender(&b, &other).await.unwrap();
        let answer = deliver_choice_answer(&b, id, "ambiguous".into()).await;
        assert!(matches!(answer, ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 409, .. })));
        assert!(!dismiss_prompt(&b, id));
        assert_eq!(pending_dialog_events_json(&b, &a).await.unwrap().len(), 1);
        dismiss_session_prompt(&b, &a, id);
        assert!(pending_dialog_events_json(&b, &a).await.unwrap().is_empty());
        assert_eq!(latte_agent_core::choice::pending_prompts_for_channel(&peer).len(), 1);
        latte_agent_core::choice::clear_prompts_for_channel(&peer);
        assert_eq!(pending_dialog_events_json(&b, &other).await.unwrap().len(), 1);
        // A unique disk-only owner remains routable to older clients.
        dismiss_prompt(&b, id);
        assert!(pending_dialog_events_json(&b, &other).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn disk_only_prompts_require_an_unambiguous_owner_before_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let a = add_session(&b, "ui-disk-a").await;
        let peer = add_session(&b, "ui-disk-b").await;
        let id = "shared-disk-prompt";
        for sid in [&a, &peer] {
            latte_agent_core::pending_ask::persist_prompt(dir.path(), id, sid, "{}");
        }
        assert!(!dismiss_prompt(&b, id));
        assert_eq!(prompt_owner(&b, id, None).unwrap_err().status, 409);
        dismiss_session_prompt(&b, &a, id);
        let wrong = deliver_session_choice_answer(&b, Some(&a), id, None, "wrong".into()).await;
        assert!(matches!(wrong, ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 409, .. })));
        assert_eq!(prompt_owner(&b, id, None).unwrap(), Some(peer.clone()));
        dismiss_prompt(&b, id);
        assert!(prompt_owner(&b, id, None).unwrap().is_none());
    }

    #[tokio::test]
    async fn answering_from_another_session_preserves_live_choices_and_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let owner = add_session(&b, "ui-choice-owner").await;
        let other = add_session(&b, "ui-choice-other").await;
        let tx = session_event_sender(&b, &owner).await.unwrap();
        for (choice, question) in [("scoped-live-single", None), ("scoped-live-part", Some("q1"))] {
            let event = ChatEvent::ChoiceRequested {
                choice_id: choice.into(), role_id: "manager".into(), question: "test".into(),
                multi: false, layout: String::new(), allow_upload: false, wait: true,
                options: vec![], document_path: String::new(), document_markdown: String::new(),
                questions: vec![],
            };
            let mut rx = latte_agent_core::choice::register(choice, event.clone(), tx.clone());
            latte_agent_core::choice::register_prompt(choice, event, tx.clone(), None);
            let result = deliver_session_choice_answer(
                &b, Some(&other), choice, question, "wrong".into(),
            ).await;
            assert!(matches!(result, ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 409, .. })));
            assert!(matches!(rx.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));
            assert_eq!(latte_agent_core::choice::pending_prompts_for_channel(&tx).len(), 1);
            let result = deliver_session_choice_answer(
                &b, Some(&owner), choice, question, "right".into(),
            ).await;
            assert!(matches!(result, ChoiceAnswerOutcome::DeliveredLive));
            assert_eq!(rx.try_recv().unwrap(), "right");
            assert!(latte_agent_core::choice::pending_prompts_for_channel(&tx).is_empty());
        }
    }

    #[tokio::test]
    async fn failed_session_publish_does_not_submit_chat_or_claim_preview() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-blocked").await;
        let session = resolve_session(&b, Some(&sid)).unwrap();
        let target = dir.path().join(".latte/ui-sessions/ui-blocked.jsonl");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "existing").unwrap();
        assert_eq!(chat_send(&b, Some(&sid), "blocked").await.unwrap_err().status, 500);
        assert!(session.first_user_msg.lock().is_none());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "existing");
        std::fs::remove_file(&target).unwrap();
        materialize_session(&b, &sid).await.unwrap();
        assert!(target.is_file());
    }

    #[tokio::test]
    async fn reconnect_legacy_receipt_requires_matching_session_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-legacy").await;
        let session = resolve_session(&b, Some(&sid)).unwrap();
        let wf_id = "wf-legacy";
        write_checkpoint(dir.path(), wf_id, "fixture");
        let event = serde_json::json!({
            "type":"ChoiceRequested", "role_id":"fixture", "choice_id":"timeout-wf-legacy",
            "question":"retry?", "layout":"workflow-timeout", "wait":true,
            "options":[{"label":"中止"}]
        });
        let receipt = serde_json::json!({
            "type":"timeout_receipt", "wf_id":wf_id,
            "receipt":{
                "choice_id":"timeout-wf-legacy", "session_id":sid, "created_at":1,
                "policy":{"original_wf_id":wf_id, "can_resume":false}, "answer":null
            }
        });
        let path = dir.path().join(".latte/workflow-runs/wf-legacy.jsonl");
        let old = std::fs::read_to_string(&path).unwrap();
        session.event_log.write().push(serde_json::json!({
            "type":"WorkflowFinished", "wf_id":wf_id, "status":"failed"
        }).to_string());
        // A historical prompt alone cannot establish that a decision is still open.
        session.event_log.write().push(event.to_string());
        assert!(pending_dialog_events_json(&b, &sid).await.unwrap().is_empty());
        // The session archiver can append unrelated events during an await.
        let prompt = event.to_string();
        session.event_log.write().retain(|line| line != &prompt);
        std::fs::write(&path, format!("{old}{receipt}\n")).unwrap();
        let mut wrong = event.clone();
        wrong["choice_id"] = "timeout-wf-other".into();
        session.event_log.write().push(wrong.to_string());
        assert!(pending_dialog_events_json(&b, &sid).await.unwrap().is_empty());
        session.event_log.write().push(event.to_string());
        // A compacted log can retain the dialog but lose its workflow events.
        session.event_log.write().retain(|line| !line.contains("WorkflowFinished"));
        assert_eq!(pending_dialog_events_json(&b, &sid).await.unwrap(), vec![event]);
        assert!(latte_agent_core::pending_ask::accept_answer(
            dir.path(), "timeout-wf-legacy", None, "continue",
        ).is_err());
        latte_agent_core::pending_ask::accept_answer(
            dir.path(), "timeout-wf-legacy", None, "abort",
        ).unwrap().unwrap();
        std::fs::remove_file(dir.path().join(".latte/pending-asks/timeout-wf-legacy.json")).unwrap();
        assert!(pending_dialog_events_json(&b, &sid).await.unwrap().is_empty());
        assert!(b.session_workflows.read().is_empty());
    }

    #[tokio::test]
    async fn reconnect_restores_missing_decision_from_session_without_index() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-owner").await;
        let other = add_session(&b, "ui-other").await;
        let wf_id = "wf-review";
        write_checkpoint(dir.path(), wf_id, "book_outline");
        let event = serde_json::json!({
            "type":"ChoiceRequested", "role_id":"book_outline", "choice_id":"book-review-wf-review",
            "question":"review?", "layout":"workflow-review", "wait":true, "options":[]
        });
        let receipt = serde_json::json!({
            "type":"timeout_receipt", "wf_id":wf_id, "event_json":event.to_string(),
            "receipt": {
                "choice_id":"book-review-wf-review", "session_id":sid, "created_at":1,
                "policy":{"original_wf_id":wf_id, "can_resume":true}, "answer":null
            }
        });
        let path = dir.path().join(".latte/workflow-runs/wf-review.jsonl");
        let old = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{old}{receipt}\n")).unwrap();
        for session in [&other, &sid] {
            resolve_session(&b, Some(session)).unwrap().event_log.write().push(serde_json::json!({
                "type":"WorkflowFinished", "wf_id":wf_id, "status":"awaiting_review_decision"
            }).to_string());
        }
        assert!(pending_dialog_events_json(&b, &other).await.unwrap().is_empty());
        assert!(!dir.path().join(".latte/pending-asks/book-review-wf-review.json").exists());
        // A later successful workflow must not hide an unrelated open decision.
        resolve_session(&b, Some(&sid)).unwrap().event_log.write().push(serde_json::json!({
            "type":"WorkflowFinished", "wf_id":"wf-later", "status":"ok"
        }).to_string());
        for _ in 0..2 {
            assert_eq!(pending_dialog_events_json(&b, &sid).await.unwrap(), vec![event.clone()]);
        }
        // A stale question for the same completed run must not revive it.
        std::fs::remove_file(dir.path().join(".latte/pending-asks/book-review-wf-review.json")).unwrap();
        resolve_session(&b, Some(&sid)).unwrap().event_log.write().extend([
            serde_json::json!({"type":"WorkflowFinished", "wf_id":wf_id, "status":"ok"}).to_string(),
            event.to_string(),
        ]);
        assert!(pending_dialog_events_json(&b, &sid).await.unwrap().is_empty());
        assert!(b.session_workflows.read().is_empty());
    }

    #[tokio::test]
    async fn advisor_analysis_is_on_demand_and_keeps_timeout_pending() {
        use wiremock::{matchers::{method, path}, Mock, MockServer, ResponseTemplate};

        let provider = MockServer::start().await;
        let body = serde_json::json!({
            "choices": [{"index": 0, "message": {"role": "assistant",
                "content": "verdict: warn\nreason: 需要核实已写文件\nhint: 检查本地提交"},
                "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 30, "completion_tokens": 12, "total_tokens": 42},
        });
        Mock::given(method("POST")).and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body)).expect(1)
            .mount(&provider).await;
        let mut config = latte_agent_core::AgentConfig::default();
        let model = serde_json::from_value(serde_json::json!({
            "name": "fixture", "api": "openai", "provider": "timeout-advisor-test",
            "base_url": provider.uri(), "api_key": "fixture", "tier": "premium",
            "context_window": 32000, "max_tokens": 512,
        })).unwrap();
        config.models.models.push(model);
        let mut advisor = latte_agent_core::prompts::template_for("advisor").unwrap();
        advisor.model_chain = vec!["fixture".into()];
        config.roles.insert("advisor".into(), advisor);
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend_with_config(dir.path(), config);
        let sid = add_session(&b, "ui-timeout-advisor").await;
        let run_id = "wf-advisor-fixture";
        let choice_id = "timeout-wf-advisor-fixture";
        write_checkpoint(dir.path(), run_id, "fixture");
        let question = "工具已超时，写入状态未知";
        let event = serde_json::json!({
            "type": "ChoiceRequested", "role_id": "fixture", "choice_id": choice_id,
            "question": question, "layout": "workflow-timeout", "wait": true,
            "options": [{"label": "让 Advisor 分析"}, {"label": "中止"}],
        });
        use latte_agent_core::pending_ask;
        pending_ask::persist(dir.path(), choice_id, &sid, run_id, "fixture", question, &event.to_string()).unwrap();
        let mut record = pending_ask::load(dir.path(), choice_id).unwrap();
        record.timeout = Some(pending_ask::TimeoutDecision {
            original_wf_id: run_id.into(), can_resume: false, parallel_resume: false, write_verification_step: None, command_review_step: None, analysis: None, step_retry: None, additional_step_retries: vec![],
        });
        std::fs::write(dir.path().join(format!(".latte/pending-asks/{choice_id}.json")),
            serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(pending_dialog_events_json(&b, &sid).await.unwrap().len(), 1);
        assert!(provider.received_requests().await.unwrap().is_empty());
        for _ in 0..2 {
            let response = deliver_session_choice_answer(&b, Some(&sid), choice_id, None, "advisor".into()).await;
            match response {
                ChoiceAnswerOutcome::TimeoutAnalysis(text) => assert!(text.contains("需要核实"), "{text}"),
                ChoiceAnswerOutcome::ResumeFailed(error) => panic!("Advisor failed: {error:?}"),
                _ => panic!("unexpected timeout advice reply"),
            }
        }
        let pending = pending_dialog_events_json(&b, &sid).await.unwrap();
        assert!(pending[0]["document_markdown"].as_str().unwrap().contains("需要核实"));
        assert!(matches!(deliver_session_choice_answer(&b, Some(&sid), choice_id, None, "continue".into()).await,
            ChoiceAnswerOutcome::ResumeFailed(ApiError { status: 400, .. })));
        assert!(matches!(deliver_session_choice_answer(&b, Some(&sid), choice_id, None, "abort".into()).await,
            ChoiceAnswerOutcome::DeliveredLive));
        assert!(pending_dialog_events_json(&b, &sid).await.unwrap().is_empty());
    }

    /// session 不存在 → 404。
    #[tokio::test]
    async fn resume_unknown_session_404() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let err = workflow_resume(
            &b,
            WorkflowResumeRequest {
                session_id: "ui-ghost".into(),
                wf_id: Some("wf-x".into()),
                topic: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 404);
    }

    #[tokio::test]
    async fn chat_command_resume_requires_an_explicit_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        for command in ["/wf-resume", "/wf-resume a b"] {
            let err = chat_command(&b, Some(&sid), command).await.unwrap_err();
            assert_eq!(err.status, 400);
        }
        let err = chat_command(&b, Some(&sid), "/wf-resume wf-missing-123")
            .await
            .unwrap_err();
        assert_eq!(err.status, 404);
        assert!(err.message.contains("wf-missing-123"), "{}", err.message);
    }

    /// wf_id 缺省且 session 没有失败快照 → 404。
    #[tokio::test]
    async fn resume_no_failed_workflow_404() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        let err = workflow_resume(
            &b,
            WorkflowResumeRequest {
                session_id: sid,
                wf_id: None,
                topic: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 404);
        assert!(err.message.contains("no failed workflow"));
    }

    /// 显式 wf_id 含路径穿越 → 404（load_checkpoint 的安全检查）。
    #[tokio::test]
    async fn resume_invalid_wf_id_404() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        let err = workflow_resume(
            &b,
            WorkflowResumeRequest {
                session_id: sid,
                wf_id: Some("../etc/passwd".into()),
                topic: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 404);
    }

    /// checkpoint 文件不存在 → 404。
    #[tokio::test]
    async fn resume_missing_checkpoint_404() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        let err = workflow_resume(
            &b,
            WorkflowResumeRequest {
                session_id: sid,
                wf_id: Some("wf-ghost".into()),
                topic: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 404);
    }

    /// checkpoint 有、workflow 定义没有 → 404。
    #[tokio::test]
    async fn resume_missing_workflow_def_404() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        write_checkpoint(dir.path(), "wf-a", "learn-ghost");
        let err = workflow_resume(
            &b,
            WorkflowResumeRequest {
                session_id: sid,
                wf_id: Some("wf-a".into()),
                topic: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 404);
    }

    /// 同 session 已有在跑的 workflow（guard flag 未置位）→ 409。
    #[tokio::test]
    async fn resume_conflict_409() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        b.session_workflows
            .write()
            .insert(sid.clone(), Arc::new(AtomicBool::new(false)));
        let err = workflow_resume(
            &b,
            WorkflowResumeRequest {
                session_id: sid,
                wf_id: Some("wf-a".into()),
                topic: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 409);
    }

    #[tokio::test]
    async fn resume_from_another_session_cannot_skip_a_pending_question() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-other").await;
        write_checkpoint(dir.path(), "wf-a", "learn");
        write_workflow(dir.path(), "learn");
        latte_agent_core::pending_ask::persist(
            dir.path(), "choice-owner", "ui-owner", "wf-a", "tutor", "pick", "{}",
        ).unwrap();
        let error = workflow_resume(&b, WorkflowResumeRequest {
            session_id: sid.clone(),
            wf_id: Some("wf-a".into()),
            topic: None,
        }).await.unwrap_err();
        assert_eq!(error.status, 409);
        assert!(error.message.contains("等待用户回答"));
        assert!(!b.session_workflows.read().contains_key(&sid));
    }

    /// 完整启动路径：checkpoint + workflow 定义齐全 → started=true，
    /// 响应带回 checkpoint 的 wf_id 与 workflow 名；guard 已注册。
    /// （spawn 出去的 run 没有可用模型会随即失败，不影响响应断言。）
    #[tokio::test]
    async fn resume_starts_and_registers_guard() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        write_checkpoint(dir.path(), "wf-a", "learn");
        write_workflow(dir.path(), "learn");
        let resp = workflow_resume(
            &b,
            WorkflowResumeRequest {
                session_id: sid.clone(),
                wf_id: Some("wf-a".into()),
                topic: None,
            },
        )
        .await
        .expect("resume should start");
        assert_eq!(resp["started"], serde_json::json!(true));
        assert_eq!(resp["wf_id"], serde_json::json!("wf-a"));
        assert_eq!(resp["name"], serde_json::json!("learn"));
        assert!(
            b.session_workflows.read().contains_key(&sid),
            "guard 应在 spawn 前注册"
        );
    }

    /// 续跑的工具 cwd 是 session 工作空间，不是 UI 的项目根。
    /// 断点仍从项目 `.latte` 读取（工作空间里的 `.latte` 是指回那里的软链）。
    #[tokio::test]
    async fn resume_writes_checkpoint_into_session_workspace() {
        let project = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let b = make_backend(project.path());
        write_workflow(project.path(), "learn");
        // 工作空间没有软链，断点只存在于会话自己的 .latte 目录。
        write_checkpoint(workspace.path(), "wf-a", "learn");
        let h = crate::sessions::create_session_handle(
            "ui-ws".into(),
            "manager",
            &b.merged,
            &b.resolver,
            project.path(),
            Some(workspace.path()),
            None,
            None,
            &b.subsession_store,
        )
        .await
        .expect("session");
        b.sessions
            .write()
            .insert("ui-ws".into(), std::sync::Arc::new(h));
        workflow_resume(
            &b,
            WorkflowResumeRequest {
                session_id: "ui-ws".into(),
                wf_id: Some("wf-a".into()),
                topic: None,
            },
        )
        .await
        .expect("resume should start");

        let runs = workspace.path().join(".latte/workflow-runs");
        let mut saw_new = false;
        for _ in 0..50 {
            if let Ok(rd) = std::fs::read_dir(&runs) {
                saw_new = rd
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy() != "wf-a.jsonl");
                if saw_new {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            saw_new,
            "新的 checkpoint 应出现在 session 工作空间 {}，而不是项目根",
            runs.display()
        );
    }

    /// wf_id 缺省 → 回退到 controller 的 last_failed_workflow 快照。
    #[tokio::test]
    async fn resume_falls_back_to_last_failed_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        write_checkpoint(dir.path(), "wf-snap", "learn");
        write_workflow(dir.path(), "learn");
        let h = resolve_session(&b, Some(&sid)).unwrap();
        h.try_controller()
            .expect("spawned")
            .set_last_failed_workflow(latte_agent_core::controller::FailedWorkflow {
                name: "learn".into(),
                wf_id: "wf-snap".into(),
                summary: "boom".into(),
                failed_at_unix_ms: 1,
            });
        let resp = workflow_resume(
            &b,
            WorkflowResumeRequest {
                session_id: sid,
                wf_id: None,
                topic: None,
            },
        )
        .await
        .expect("resume via snapshot should start");
        assert_eq!(resp["wf_id"], serde_json::json!("wf-snap"));
    }

    #[test]
    fn supervisor_driver_ack_or_pending_command_counts_as_live_resume_without_gate() {
        use latte_agent_core::controller::SessionResumeOutcome;
        assert!(is_live_session_resume(SessionResumeOutcome {
            driver_resumed: true,
            ..Default::default()
        }));
        assert!(is_live_session_resume(SessionResumeOutcome {
            gate_paused_for_ms: Some(10),
            ..Default::default()
        }));
        assert!(is_live_session_resume(SessionResumeOutcome {
            driver_command_pending: true,
            ..Default::default()
        }));
        assert!(!is_live_session_resume(SessionResumeOutcome::default()));
    }

    /// ▶ 重启兜底：gate 未暂停（模拟 server 重启后新 spawn 的
    /// controller，旧 workflow task 已消亡），但有可续跑的快照 →
    /// chat_resume_session 从 checkpoint 拉起续跑。
    #[tokio::test]
    async fn chat_resume_session_falls_back_to_workflow_resume() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        write_checkpoint(dir.path(), "wf-paused", "learn");
        write_workflow(dir.path(), "learn");
        let h = resolve_session(&b, Some(&sid)).unwrap();
        h.try_controller()
            .expect("spawned")
            .set_last_failed_workflow(latte_agent_core::controller::FailedWorkflow {
                name: "learn".into(),
                wf_id: "wf-paused".into(),
                summary: String::new(),
                failed_at_unix_ms: 0,
            });
        chat_resume_session(&b, Some(&sid))
            .await
            .expect("resume ok");
        assert!(
            b.session_workflows.read().contains_key(&sid),
            "兜底应注册续跑 guard（workflow 从 checkpoint 拉起）"
        );
    }

    /// controller 已经懒 spawn 但没有拿到 cold-start seed 时，▶ 仍应
    /// 从 session event_log 找到中断 workflow 并拉起 checkpoint resume。
    #[tokio::test]
    async fn chat_resume_session_scans_event_log_when_seed_missing() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        write_checkpoint(dir.path(), "wf-interrupted", "learn");
        write_workflow(dir.path(), "learn");
        let h = resolve_session(&b, Some(&sid)).unwrap();
        h.event_log
            .write()
            .push(r#"{"type":"WorkflowStarted","name":"learn","wf_id":"wf-interrupted"}"#.into());
        assert!(
            h.try_controller()
                .expect("controller spawned before log append")
                .last_failed_workflow()
                .is_none(),
            "测试前置条件：controller 没有 seed 快照"
        );

        chat_resume_session(&b, Some(&sid))
            .await
            .expect("resume ok");
        assert!(
            b.session_workflows.read().contains_key(&sid),
            "event_log fallback 应注册 checkpoint resume guard"
        );
    }

    /// gate 真的暂停着（进程内暂停）→ 走 live resume 释放 gate，
    /// 不得重复触发 checkpoint 续跑（否则同一会话跑两份 workflow）。
    #[tokio::test]
    async fn chat_resume_session_live_pause_does_not_spawn_resume() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        write_checkpoint(dir.path(), "wf-paused", "learn");
        write_workflow(dir.path(), "learn");
        let h = resolve_session(&b, Some(&sid)).unwrap();
        let c = h.try_controller().expect("spawned");
        c.set_last_failed_workflow(latte_agent_core::controller::FailedWorkflow {
            name: "learn".into(),
            wf_id: "wf-paused".into(),
            summary: String::new(),
            failed_at_unix_ms: 0,
        });
        c.pause_session();
        chat_resume_session(&b, Some(&sid))
            .await
            .expect("resume ok");
        assert!(
            b.session_workflows.read().get(&sid).is_none(),
            "live 恢复只释放 gate，不该再起一份续跑"
        );
    }

    /// 回归（ui-46389）：server 重启后旧 workflow 已消亡；用户在新进程里
    /// ⏸→▶ 时 gate 报告「刚被暂停过」，不能因此判成 live 而跳过续跑。
    #[tokio::test]
    async fn chat_resume_session_cold_start_pause_then_resume_still_resumes_workflow() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        write_checkpoint(dir.path(), "wf-interrupted", "learn");
        write_workflow(dir.path(), "learn");
        let h = resolve_session(&b, Some(&sid)).unwrap();
        h.event_log
            .write()
            .push(r#"{"type":"WorkflowStarted","name":"learn","wf_id":"wf-interrupted"}"#.into());
        h.try_controller().expect("spawned").pause_session();

        chat_resume_session(&b, Some(&sid))
            .await
            .expect("resume ok");
        assert!(
            b.session_workflows.read().contains_key(&sid),
            "孤儿 workflow 必须从 checkpoint 拉起，不能被 gate 的「刚暂停过」吞掉"
        );
    }

    /// 本进程里这条 session 已经有 workflow 在跑：▶ 必须 409，
    /// 不能吞掉后再起一条并行流水线。
    #[tokio::test]
    async fn chat_resume_session_live_workflow_returns_409() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        write_checkpoint(dir.path(), "wf-live", "learn");
        write_workflow(dir.path(), "learn");
        let flag = Arc::new(AtomicBool::new(false));
        b.session_workflows.write().insert(sid.clone(), flag);
        let h = resolve_session(&b, Some(&sid)).unwrap();
        h.try_controller()
            .expect("spawned")
            .set_last_failed_workflow(latte_agent_core::controller::FailedWorkflow {
                name: "learn".into(),
                wf_id: "wf-live".into(),
                summary: String::new(),
                failed_at_unix_ms: 0,
            });
        let err = chat_resume_session(&b, Some(&sid))
            .await
            .expect_err("live run 应 409");
        assert_eq!(err.status, 409);
    }

    /// chat_abort 连带取消该 session 事件流上的 workflow：flag 置位 +
    /// 从 guard map 移除。
    #[tokio::test]
    async fn chat_abort_cancels_session_workflow() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-s1").await;
        let flag = Arc::new(AtomicBool::new(false));
        b.session_workflows
            .write()
            .insert(sid.clone(), flag.clone());
        chat_abort(&b, Some(&sid)).await.expect("abort");
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// chat_abort 连带翻转任务看板的 workflow 取消旗标——原本只在
    /// `tasks.workflow_cancels`（按 task_id 索引），chat 侧中止补一条
    /// session→task 反查让看板 workflow 也停。
    #[tokio::test]
    async fn chat_abort_flips_task_board_workflow_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let task_id = "LAT-100";
        let sid_owned = add_session(&b, "ui-board-1").await;
        let sid = sid_owned.as_str();
        // 模拟 dispatch_task 后的状态：in_progress + workflow_cancels 登记 +
        // runs 末尾一条指向该 session 且未结束。
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut t = crate::tasks::Task {
            schema: 1,
            id: task_id.into(),
            title: "看板任务".into(),
            description: String::new(),
            priority: 3,
            state: "in_progress".into(),
            labels: vec![],
            task_type: None,
            parent_id: None,
            sub_order: 0,
            scheduled_at: None,
            workflow: None,
            needs_split: false,
            outline_path: None,
            doc_path: None,
            paths: vec![],
            artifact_paths: None,
            depends_on: vec![],
            dispatch_pending: false,
            isolated: None,
            worktree: None,
            runs: vec![TaskRun {
                session_id: sid.into(),
                started_at: 0,
                ended_at: None,
                result: None,
            }],
            created_at: 0,
            updated_at: 0,
            history: vec![],
        };
        crate::tasks::Task::set_state(&mut t, "in_progress", "user", None, 0);
        b.tasks.write().insert_task_for_test(t);
        b.tasks
            .write()
            .register_workflow_cancel(task_id, flag.clone());
        assert!(!flag.load(std::sync::atomic::Ordering::Relaxed));
        // 必须走真正的 `chat_abort`：它曾在 `if let … = tasks.read()…` 的体内
        // 再拿 `tasks.write()`（读守卫活到 if-let 结束）→ 同线程自死锁，整个
        // 看板 API 卡死。
        // 死锁会堵死当前线程，`tokio::time::timeout` 在单线程测试运行时里
        // 永远轮询不到——所以放到独立线程 + 独立运行时，由本线程限时等结果，
        // 回归表现为失败而不是测试挂死。
        let (tx, rx) = std::sync::mpsc::channel();
        let b2 = b.clone();
        let sid2 = sid.to_string();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _ = tx.send(rt.block_on(chat_abort(&b2, Some(&sid2))));
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("chat_abort 不得死锁")
            .expect("abort");
        assert!(
            flag.load(std::sync::atomic::Ordering::Relaxed),
            "flip_workflow_cancel 必须置位旗标"
        );
        // flip 不消耗 map 条目（abort_task / apply 路径还会用到 take）。
        assert!(
            b.tasks.write().take_workflow_cancel(task_id).is_some(),
            "flip 不应移除旗标"
        );
    }

    #[tokio::test]
    async fn delete_session_cleans_both_state_roots_without_touching_shared_runs() {
        let project = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let b = make_backend(project.path());
        let roots = [project.path(), workspace.path()];
        for sid in ["ui-owner", "ui-peer"] {
            let h = crate::sessions::create_session_handle(
                sid.into(), "manager", &b.merged, &b.resolver, project.path(),
                Some(workspace.path()), None, None, &b.subsession_store,
            ).await.unwrap();
            b.sessions.write().insert(sid.into(), Arc::new(h));
            for cwd in roots {
                let run = format!("wf-{sid}");
                let runs = cwd.join(".latte/workflow-runs");
                std::fs::create_dir_all(runs.join("delegates").join(sid)).unwrap();
                std::fs::write(runs.join(format!("{run}.jsonl")), serde_json::json!({
                    "type":"meta", "wf_id":run, "workflow_name":"learn",
                    "topic":"test", "started_at":1, "session_id":sid
                }).to_string()).unwrap();
                latte_agent_core::pending_ask::persist(
                    cwd, &format!("choice-{sid}"), sid, &run, "tutor", "test", "{}",
                ).unwrap();
            }
        }
        delete_session(&b, "ui-owner").await.unwrap();
        for cwd in roots {
            let runs = cwd.join(".latte/workflow-runs");
            for (sid, keep) in [("ui-owner", false), ("ui-peer", true)] {
                assert_eq!(runs.join(format!("wf-{sid}.jsonl")).exists(), keep);
                assert_eq!(runs.join("delegates").join(sid).exists(), keep);
                assert_eq!(latte_agent_core::pending_ask::load(cwd, &format!("choice-{sid}")).is_some(), keep);
            }
        }
    }

    /// **删除** session 必须和 abort 一样掐掉它的 workflow。
    ///
    /// 漏了这一步的后果是最贵的一类：删掉的会话在后台继续调模型、继续
    /// 写 `.latte/` 产物、往已无订阅者的 broadcast 发事件，guard 条目也
    /// 永久残留（`controller.abort()` 置的是 controller 自己的
    /// cancel_flag，掐不到 workflow run 的独立句柄）。
    /// 顺带：落盘的孤儿 ask 记录也该跟着走 —— 它们是按 session_id
    /// 归属被补发的，session 没了就补不到任何地方。
    #[tokio::test]
    async fn delete_session_cancels_workflow_and_clears_pending_asks() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-del-1").await;

        let flag = Arc::new(AtomicBool::new(false));
        b.session_workflows
            .write()
            .insert(sid.clone(), flag.clone());

        // 一条属于该 session 的孤儿 ask 记录（+ 它的 checkpoint，
        // 否则 load_for_session 会因 checkpoint 缺失先把它滤掉）。
        write_checkpoint(dir.path(), "wf-del-1", "learn");
        latte_agent_core::pending_ask::persist(
            dir.path(),
            "choice-tutor-0",
            &sid,
            "wf-del-1",
            "tutor",
            "选哪个？",
            r#"{"type":"ChoiceRequested"}"#,
        ).unwrap();
        assert!(latte_agent_core::pending_ask::load(dir.path(), "choice-tutor-0").is_some());

        delete_session(&b, &sid).await.expect("delete");

        assert!(
            flag.load(std::sync::atomic::Ordering::Relaxed),
            "删 session 必须置位 workflow 的取消旗标，否则它继续在后台烧钱"
        );
        assert!(
            b.session_workflows.read().is_empty(),
            "guard 条目必须清掉，否则同 id 复用时永远 409"
        );
        assert!(
            latte_agent_core::pending_ask::load(dir.path(), "choice-tutor-0").is_none(),
            "该 session 的孤儿 ask 记录应随 session 一起删除"
        );
    }

    /// at-most-one guard 必须用 RAII 释放：workflow 执行链上任意 panic
    /// 都会 unwind 跳过手写的 `remove`，留下一条 `flag=false` 的僵尸
    /// 条目，而 409 的判据正是 `!flag.load()` —— 该 session 之后所有
    /// 续跑永远 409，只能靠 chat_abort 或重启自愈。
    #[tokio::test]
    async fn session_workflow_guard_releases_even_on_panic() {
        let runs: Arc<parking_lot::RwLock<std::collections::HashMap<String, Arc<AtomicBool>>>> =
            Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new()));
        let sid = "ui-panic-1".to_string();
        let owner = Arc::new(AtomicBool::new(false));
        runs.write().insert(sid.clone(), owner.clone());

        let runs2 = runs.clone();
        let sid2 = sid.clone();
        let joined = tokio::spawn(async move {
            let _guard = SessionWorkflowGuard {
                runs: runs2,
                session_id: sid2,
                owner,
            };
            panic!("模拟 workflow 执行链上的 panic");
        })
        .await;
        assert!(joined.is_err(), "task 应该确实 panic 了");

        assert!(
            runs.read().is_empty(),
            "panic unwind 也必须释放 guard，否则该 session 永久 409"
        );
    }

    /// An aborted old workflow may unwind after a replacement run has
    /// already claimed the same session id. The old guard must only remove
    /// its own Arc owner, never the replacement (ABA-safe cleanup).
    #[test]
    fn session_workflow_guard_does_not_remove_new_owner() {
        let runs: Arc<parking_lot::RwLock<std::collections::HashMap<String, Arc<AtomicBool>>>> =
            Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new()));
        let sid = "ui-aba-1".to_string();
        let old_owner = Arc::new(AtomicBool::new(false));
        runs.write().insert(sid.clone(), old_owner.clone());
        let old_guard = SessionWorkflowGuard {
            runs: runs.clone(),
            session_id: sid.clone(),
            owner: old_owner.clone(),
        };

        let removed = runs.write().remove(&sid).expect("old owner present");
        removed.store(true, std::sync::atomic::Ordering::Relaxed);
        let new_owner = Arc::new(AtomicBool::new(false));
        runs.write().insert(sid.clone(), new_owner.clone());
        let new_guard = SessionWorkflowGuard {
            runs: runs.clone(),
            session_id: sid.clone(),
            owner: new_owner.clone(),
        };

        drop(old_guard);
        assert!(
            runs.read()
                .get(&sid)
                .is_some_and(|current| Arc::ptr_eq(current, &new_owner)),
            "old guard must not remove the replacement workflow"
        );

        drop(new_guard);
        assert!(runs.read().get(&sid).is_none());
    }

    /// 右键「终止此分派」只掐目标 subsession，兄弟分派的旗标不动 ——
    /// 这正是它区别于 per-turn cancel 的意义（DAG 并行波里
    /// req_review ‖ code_review，停一条不该连带另一条）。
    #[tokio::test]
    async fn chat_cancel_subagent_targets_only_that_dispatch() {
        use latte_agent_core::sub_cancel;
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-sub-1").await;

        let target = sub_cancel::register_for_session("sub-api-target", Some(&sid));
        let sibling = sub_cancel::register_for_session("sub-api-sibling", Some(&sid));
        let other_sid = add_session(&b, "ui-sub-other").await;
        let other = sub_cancel::register_for_session("sub-api-other", Some(&other_sid));
        let _target_guard = sub_cancel::SubCancelGuard("sub-api-target".into());
        let _sibling_guard = sub_cancel::SubCancelGuard("sub-api-sibling".into());
        let _other_guard = sub_cancel::SubCancelGuard("sub-api-other".into());

        let err = chat_cancel_subagent(&b, Some(&other_sid), "sub-api-target")
            .await
            .expect_err("另一会话不能取消目标分派");
        assert_eq!(err.status, 404);
        assert!(!target.load(std::sync::atomic::Ordering::SeqCst));

        chat_cancel_subagent(&b, Some(&sid), "sub-api-target")
            .await
            .expect("目标分派在跑，应能终止");

        assert!(
            target.load(std::sync::atomic::Ordering::SeqCst),
            "目标分派旗标必须置位"
        );
        assert!(
            !sibling.load(std::sync::atomic::Ordering::SeqCst),
            "兄弟分派必须不受影响，否则退化成 per-turn 取消"
        );

        assert!(!other.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// 分派已结束（登记已摘除）时必须回 404，让前端提示「该分派已
    /// 结束」而不是假装终止成功。用户右键到点确认之间分派跑完是正常
    /// 竞态，不该报错。
    #[tokio::test]
    async fn chat_cancel_subagent_404s_for_finished_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let sid = add_session(&b, "ui-sub-2").await;

        let err = chat_cancel_subagent(&b, Some(&sid), "sub-api-already-done")
            .await
            .expect_err("已结束的分派应回错误");
        assert_eq!(err.status, 404, "必须是 404，前端据此走「已结束」提示");
    }
}

#[cfg(test)]
mod hot_reload_tests {
    use super::*;

    fn make_backend(dir: &std::path::Path) -> UiBackend {
        let cfg = latte_agent_core::AgentConfig::default();
        let resolver = latte_agent_core::ModelResolver::from_config(&cfg).expect("resolver");
        UiBackend::new(crate::UiBackendConfig {
            agent_config: cfg,
            model_resolver: resolver,
            role: None,
            tier: None,
            model_id: None,
            cwd: Some(dir.to_path_buf()),
            agents_config: ".latte/agents.d".into(),
        })
        .expect("backend")
    }

    /// 角色编辑器保存（create/save）必须推进共享 resolver 代际并让
    /// 角色模型指派即刻可读——运行中 session 的热重载依赖这个信号。
    #[test]
    fn role_save_bumps_resolver_generation() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let g0 = b.resolver.generation();

        create_role(&b, "architect", "Architect").expect("create role");
        assert_eq!(b.resolver.generation(), g0 + 1, "create_role 推进代际");

        save_role_config(
            &b,
            SaveRoleConfigRequest {
                id: "architect".into(),
                name: "Architect".into(),
                icon: String::new(),
                model_tier: "premium".into(),
                model_chain: vec!["m1".into()],
                temperature: None,
                tools: vec![],
                code_paths: vec![],
                description: None,
                prompt: String::new(),
            },
        )
        .expect("save role");
        assert_eq!(b.resolver.generation(), g0 + 2, "save_role_config 推进代际");
        let (chain, tier) = b
            .resolver
            .role_model_assignment("architect")
            .expect("assignment");
        assert_eq!(chain, vec!["m1".to_string()]);
        assert_eq!(
            tier,
            Some(latte_agent_core::model_resolver::ModelTier::Premium)
        );
    }

    /// 模型保存（create_model）推进代际（回归：此前只改 merged 不动
    /// resolver，新值对任何 session 都不生效）。
    #[test]
    fn model_save_bumps_resolver_generation() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        let g0 = b.resolver.generation();
        create_model(
            &b,
            CreateModelRequest {
                target: "project".into(),
                def: ModelDef {
                    name: "m1".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: "http://localhost:1".into(),
                    api_key: "k".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: None,
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                },
            },
        )
        .expect("create model");
        assert_eq!(b.resolver.generation(), g0 + 1);
        assert!(b.resolver.build_model("m1").is_ok(), "新模型即刻可解析");
    }

    /// 回归：model 只在磁盘上（server 启动后才写入的文件，如用户手动
    /// 编辑的 `models.d/glm.toml`），内存 catalog 是旧快照没有它 ——
    /// PATCH 必须回退磁盘扫描取基准值（与 `GET /api/models` 列表同源），
    /// 而不是直接 404。
    #[test]
    fn update_model_falls_back_to_disk_scan() {
        let dir = tempfile::tempdir().unwrap();
        let b = make_backend(dir.path());
        // 磁盘上放一个 model 文件，内存 catalog 里没有它。
        let models_d = dir.path().join(".latte/models.d");
        std::fs::create_dir_all(&models_d).unwrap();
        std::fs::write(
            models_d.join("diskonly__m1.toml"),
            "name = \"m1\"\n\
             api = \"openai\"\n\
             provider = \"diskonly\"\n\
             base_url = \"http://localhost:1\"\n\
             api_key = \"sk-old\"\n\
             context_window = 32000\n\
             max_tokens = 4096\n",
        )
        .unwrap();

        let out = update_model(
            &b,
            "diskonly/m1",
            "project",
            ModelPatch {
                api_key: Some("sk-new".into()),
                ..Default::default()
            },
        )
        .expect("PATCH 应回退磁盘扫描而不是 404");

        // 补丁字段生效，未打补丁的字段保留磁盘现值。
        assert_eq!(out.def.api_key, "sk-new");
        assert_eq!(out.def.context_window, 32000);
        // 落盘回原文件，而不是新建别的文件。
        assert!(out.file_path.ends_with("diskonly__m1.toml"));
        // 内存 catalog 同步补上，后续 PATCH 直接命中。
        let cfg = b.merged.read();
        assert!(cfg
            .models
            .models
            .iter()
            .any(|m| m.provider == "diskonly" && m.name == "m1" && m.api_key == "sk-new"));
    }
}
