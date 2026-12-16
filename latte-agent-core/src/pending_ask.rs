//! 阻塞 `ask` 挂起项的**跨进程**落盘记录。
//!
//! [`crate::choice`] 的 `PENDING` 是进程内路由表：`choice_id` →
//! `oneshot::Sender`。它解决"弹框事件丢了"，解决不了"进程没了"——
//! 服务器一重启，等待答案的 oneshot、正 park 的 workflow future、
//! 整个 AgentRunner 一起消失。答案再也没有活着的接收方可投，那一步
//! 永远不会继续。
//!
//! 但让 session 继续下去并不需要"把等待方救活"。resume 的地基本来就
//! 是从 checkpoint 预载已答问题（[`crate::workflow::AnswerLog`] +
//! `CheckpointRecord::Answer`），所以只要知道这个挂起的 ask 属于哪个
//! run，就能这样闭环：
//!
//! 1. 挂起时把 `(choice_id, session_id, wf_id, role_id, question,
//!    弹框事件快照)` 落盘到 `<cwd>/.latte/pending-asks/<choice_id>.json`；
//! 2. 重启后 SSE / `GET /api/chat/pending-prompts` 把它当成**仍然可答**
//!    的弹框补发给前端（[`load_for_session`]）；
//! 3. 用户点确认 → `POST /api/chat/choice-answer` 在内存表里找不到等待
//!    方，转而命中这条记录 → 把答案补写成一条 `Answer` 行
//!    （[`crate::workflow::record_answer_for_run`]）→ 触发
//!    `POST /api/workflows/resume`；
//! 4. 续跑的 run 跳过已完成的 step，走到同一个 `ask` 时 `recall` 直接
//!    命中，不再弹框，流水线继续。
//!
//! 落盘位置跟 checkpoint 同一个 `.latte/` 根（`workflow-runs` 的邻居），
//! 因为这两份东西必须同生共死：checkpoint 没了，挂起记录也没有意义。
//!
//! 只有 workflow run 里的阻塞 ask 会落盘。顶层 turn 的 fire-and-forget
//! ask 没有等待方也没有 checkpoint（答案就是下一条 user 消息），
//! CLI / 测试里的 run 没有 session_id（无从续跑），两者都跳过。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepTimeoutRetry {
    pub(crate) workflow: String,
    pub(crate) step: String,
    pub(crate) speaker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) item: Option<String>,
    pub(crate) budget_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeoutDecision {
    pub original_wf_id: String,
    pub can_resume: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parallel_resume: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_verification_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_review_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_retry: Option<StepTimeoutRetry>,
    // Keep the first grant in the legacy field for existing decision files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_step_retries: Vec<StepTimeoutRetry>,
}

// Keep execution grants independent of the UI snapshot. Advisor text can
// change while a decision is open and never grants permission to resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TimeoutReceipt {
    choice_id: String,
    session_id: String,
    created_at: u64,
    policy: TimeoutDecision,
    answer: Option<String>,
}

impl TimeoutReceipt {
    fn from_record(rec: &PendingAsk) -> Option<Self> {
        let mut policy = rec.timeout.clone()?;
        policy.analysis = None;
        Some(Self {
            choice_id: rec.choice_id.clone(),
            session_id: rec.session_id.clone(),
            created_at: rec.created_at,
            policy,
            answer: rec.answer.clone(),
        })
    }

    fn matches_policy(&self, rec: &PendingAsk) -> bool {
        let Some(mut current) = Self::from_record(rec) else { return false };
        // Manual reconciliation is checked again by accept_answer before
        // committing a continue decision. Only that transition can enable it.
        if self.answer.is_none() && !self.policy.can_resume
            && (self.policy.write_verification_step.is_some() || self.policy.command_review_step.is_some())
        {
            current.policy.can_resume = false;
        }
        current.answer.clone_from(&self.answer);
        current == *self
    }

    fn matches(&self, rec: &PendingAsk) -> bool {
        self.answer == rec.answer && self.matches_policy(rec)
    }
}

fn check_timeout_policy(cwd: &Path, rec: &PendingAsk) -> std::io::Result<Option<TimeoutReceipt>> {
    let state = crate::workflow::load_checkpoint(cwd, &rec.wf_id).map_err(std::io::Error::other)?;
    if let Some(receipt) = &state.timeout_receipt {
        if !receipt.matches_policy(rec) {
            return Err(std::io::Error::other("超时处置策略与检查点不匹配"));
        }
    }
    Ok(state.timeout_receipt)
}

/// 一条落盘的挂起阻塞 ask。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingAsk {
    /// 本次提问的 id（= 内存表的键，也是文件名）。
    pub choice_id: String,
    /// 所属 UI session —— 续跑要用它 resolve session。
    pub session_id: String,
    /// 所属 workflow run 的 checkpoint id。
    ///
    /// **空字符串 = 非阻塞弹框**（fire-and-forget 的 ask、
    /// `PlanProposed`）：它们没有 workflow checkpoint，重启后也无从
    /// "续跑"，但用户**仍然需要看到并回答**——答案作为下一条 user
    /// 消息回喂即可。[`load_for_session`] 对这类记录跳过 checkpoint
    /// 校验，直接补发。
    pub wf_id: String,
    /// 提问的角色。
    pub role_id: String,
    /// 问题原文（trim 后）：`AnswerLog::recall` 的匹配键，补写
    /// `Answer` 行时必须与它逐字一致，否则续跑会重新弹框。
    pub question: String,
    /// 弹框事件快照（前端事件 JSON，与 SSE / history 同构）。
    /// 存 JSON 字符串而不是 `ChatEvent`：落盘格式不该被内部枚举的
    /// 演进绑死，读回时解析失败就跳过这条，不至于让整个目录不可读。
    pub event_json: String,
    /// 落盘时间（秒）。用于淘汰陈旧记录。
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    partial_answers: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub recovery_done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TimeoutDecision>,
}

/// 超过这个年龄的挂起记录不再补发。用户一周前没答的题，续跑的上下文
/// 早已不成立，弹出来只会让人困惑（记录本身留着，便于排查）。
const MAX_AGE_SECS: u64 = 7 * 24 * 3600;

static RECOVERY: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct RecoveryGuard {
    file: std::fs::File,
    _local: std::sync::MutexGuard<'static, ()>,
}

impl Drop for RecoveryGuard {
    fn drop(&mut self) {
        // Closing our descriptor alone may leave the lock held by a copy
        // inherited by a child. Unlock before releasing the process mutex.
        if let Err(error) = self.file.unlock() {
            tracing::warn!(%error, "could not unlock workflow decisions");
        }
    }
}

// Keep same-process submissions queued (including multi-question dialogs).
// Lock a stable file: the JSON file itself is replaced on every write.
fn lock_recovery(cwd: &Path) -> std::io::Result<RecoveryGuard> {
    let local = RECOVERY.lock().unwrap_or_else(|e| e.into_inner());
    let root = dir(cwd);
    std::fs::create_dir_all(&root)?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true)
        .open(root.join(".recovery.lock"))?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => std::io::Error::new(
            std::io::ErrorKind::WouldBlock, "其他进程正在更新工作流待办，请重试",
        ),
        std::fs::TryLockError::Error(error) => error,
    })?;
    Ok(RecoveryGuard { file, _local: local })
}

// Internal writes have no interactive caller to retry a conflict. Allow a
// short wait for another process to finish without sleeping under RECOVERY.
fn lock_for_workflow(cwd: &Path) -> std::io::Result<RecoveryGuard> {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    loop {
        match lock_recovery(cwd) {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
                && start.elapsed() < Duration::from_millis(250) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

fn lock_cleanup(cwd: &Path) -> Option<RecoveryGuard> {
    if !dir(cwd).exists() {
        return None;
    }
    lock_for_workflow(cwd).map_err(|error| {
        tracing::warn!(%error, "无法锁定工作流待办，保留原记录");
    }).ok()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn dir(cwd: &Path) -> PathBuf {
    cwd.join(".latte").join("pending-asks")
}

/// `choice_id` 来自进程内生成（`choice-{role_id}-{seq}`），但 role_id
/// 源自配置文件，仍按路径分量校验后再拼文件名。
fn safe_id(choice_id: &str) -> bool {
    !choice_id.is_empty()
        && !choice_id.contains('/')
        && !choice_id.contains('\\')
        && !choice_id.contains("..")
        && choice_id.len() <= 200
}

fn path_for(cwd: &Path, choice_id: &str) -> Option<PathBuf> {
    safe_id(choice_id).then(|| dir(cwd).join(format!("{choice_id}.json")))
}

fn prepare_record(path: &Path, rec: &impl Serialize) -> std::io::Result<tempfile::NamedTempFile> {
    let parent = path.parent().expect("pending ask path has a parent");
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(tmp.as_file_mut(), rec)?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

fn write_record(path: &Path, rec: &PendingAsk) -> std::io::Result<()> {
    prepare_record(path, rec)?.persist(path).map_err(|error| error.error)?;
    Ok(())
}

// Initial publication never replaces a decision. Only read-modify-write
// operations need the shared lock that excludes other answering processes.
fn create_record(path: &Path, rec: &impl Serialize) -> std::io::Result<()> {
    prepare_record(path, rec)?.persist_noclobber(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    std::fs::File::open(path.parent().expect("record directory"))?.sync_all()?;
    Ok(())
}

/// 非阻塞弹框快照的落盘路径。
///
/// **必须与 [`path_for`] 不同名**：同一个 `choice_id` 可能同时存在
/// 两类记录语义（阻塞 ask 走 [`persist`]，非阻塞弹框走
/// [`persist_prompt`]），而 `deliver_choice_answer` 会先销账非阻塞
/// 那份、再读阻塞那份 —— 共用文件名会让前一步把后一步要读的记录删掉。
///
/// 文件名带 `session_id`：`choice_id` 只是「角色 + 序号」（如
/// `plan-manager-0`），同一 cwd 下两个 session（两个 UI 会话、或 UI +
/// CLI 各跑一个 manager）会撞出同一个 id。不带 sid 时后写覆盖先写，
/// 被覆盖的那个 session 在进程重启后永远找不回自己的待办弹框（实测：
/// jemalloc 仓 UI 会话与 CLI 会话并发，双方的 `plan-manager-0` 互相
/// 踩掉盘上记录）。
fn path_for_prompt(cwd: &Path, choice_id: &str, session_id: &str) -> Option<PathBuf> {
    (safe_id(choice_id) && safe_id(session_id))
        .then(|| dir(cwd).join(format!("{choice_id}.{session_id}.prompt.json")))
}

/// 落盘一条挂起记录。**在广播弹框之前调用**（同
/// [`crate::choice::register`]：反序时用户秒答会先来查表，查不到就
/// 走不到孤儿恢复路径）。
///
/// 写入失败时调用方必须停止工作流，避免展示重启后无法恢复的问答。
pub fn persist(
    cwd: &Path,
    choice_id: &str,
    session_id: &str,
    wf_id: &str,
    role_id: &str,
    question: &str,
    event_json: &str,
) -> std::io::Result<()> {
    let path = path_for(cwd, choice_id)
        .ok_or_else(|| std::io::Error::other("无效的问答编号"))?;
    let rec = PendingAsk {
        choice_id: choice_id.to_string(),
        session_id: session_id.to_string(),
        wf_id: wf_id.to_string(),
        role_id: role_id.to_string(),
        question: question.trim().to_string(),
        event_json: event_json.to_string(),
        created_at: now_secs(),
        answer: None,
        partial_answers: Default::default(),
        recovery_done: false,
        timeout: None,
    };
    create_record(&path, &rec)
}

// Keep only outstanding deliveries in this index. Reconnecting a session
// must not require parsing every historical workflow checkpoint.
fn delivery_dir(cwd: &Path) -> PathBuf {
    crate::workflow::checkpoint_dir(cwd).join("pending-decisions")
}

pub(crate) fn delivery_path(cwd: &Path, wf_id: &str) -> PathBuf {
    delivery_dir(cwd).join(format!("{wf_id}.json"))
}

fn publish_decision(cwd: &Path, record: &PendingAsk) -> std::io::Result<()> {
    let path = path_for(cwd, &record.choice_id)
        .ok_or_else(|| std::io::Error::other("无效的处置待办编号"))?;
    match create_record(&path, record) {
        Ok(()) => {}
        // A concurrent reconnect may already have published this prompt.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let current: PendingAsk = serde_json::from_slice(&std::fs::read(path)?)?;
            if current.choice_id != record.choice_id || current.session_id != record.session_id
                || current.wf_id != record.wf_id || current.answer.is_some()
                || current.event_json != record.event_json
                || TimeoutReceipt::from_record(&current) != TimeoutReceipt::from_record(record)
            {
                return Err(error);
            }
        }
        Err(error) => return Err(error),
    }
    let _ = std::fs::remove_file(delivery_path(cwd, &record.wf_id));
    Ok(())
}

fn restore_decision(
    cwd: &Path, session: Option<&str>, wf_id: &str, state: &crate::workflow::CheckpointState,
) -> std::io::Result<()> {
    let marker = delivery_path(cwd, wf_id);
    let Some(receipt) = &state.timeout_receipt else {
        // An interrupted reservation without a receipt cannot authorize a run.
        // An unavailable index is unrelated to checkpoints without a decision.
        return match marker.try_exists() {
            Ok(true) => Err(std::io::Error::other("待办缺少超时处置检查点")),
            Ok(false) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => Ok(()),
            Err(error) => Err(error),
        };
    };
    if Some(receipt.session_id.as_str()) != session || receipt.policy.original_wf_id != wf_id {
        return Ok(());
    }
    let path = path_for(cwd, &receipt.choice_id)
        .ok_or_else(|| std::io::Error::other("无效的处置待办编号"))?;
    if receipt.answer.is_some() || handoff_path(cwd, wf_id).try_exists()?
        || crate::workflow::retirement_path(cwd, wf_id).try_exists()? || path.try_exists()?
    {
        // An existing prompt may already contain Advisor analysis or verified
        // writes. Normal resume validation checks its policy separately.
        let _ = std::fs::remove_file(marker);
        return Ok(());
    }
    let event_json = state.timeout_event.as_ref()
        .ok_or_else(|| std::io::Error::other("检查点缺少待办快照"))?;
    let event: serde_json::Value = serde_json::from_str(event_json)?;
    let layout = match receipt.choice_id.strip_suffix(wf_id) {
        Some("timeout-") => "workflow-timeout",
        Some("book-review-") => "workflow-review",
        _ => return Err(std::io::Error::other("处置待办编号与检查点不匹配")),
    };
    if event["type"] != "ChoiceRequested" || event["choice_id"] != receipt.choice_id
        || event["wait"] != true || event["layout"] != layout
    {
        return Err(std::io::Error::other("处置待办快照与检查点不匹配"));
    }
    let field = |key: &str| event[key].as_str().map(String::from)
        .ok_or_else(|| std::io::Error::other("处置待办快照不完整"));
    publish_decision(cwd, &PendingAsk {
        choice_id: receipt.choice_id.clone(),
        session_id: receipt.session_id.clone(),
        wf_id: wf_id.into(),
        role_id: field("role_id")?,
        question: field("question")?,
        event_json: event_json.clone(),
        created_at: receipt.created_at,
        answer: None,
        partial_answers: Default::default(),
        recovery_done: false,
        timeout: Some(receipt.policy.clone()),
    })
}

/// A Web reconnect may know the interrupted run even when the delivery
/// index was lost. Never search through unrelated workflow checkpoints.
pub fn recover_session_decision(cwd: &Path, session: &str, wf_id: &str) {
    recover_session_decision_with_history(cwd, session, wf_id, |_| None)
}

/// Older receipts saved policy but omitted the prompt. Consult the owning
/// session lazily and use its event only for presentation, never for grants.
pub fn recover_session_decision_with_history(
    cwd: &Path, session: &str, wf_id: &str, lookup: impl FnOnce(&str) -> Option<String>,
) {
    if crate::workflow::validate_checkpoint_id(wf_id).is_err() { return; }
    if ["timeout-", "book-review-"].iter().any(|prefix| {
        path_for(cwd, &format!("{prefix}{wf_id}")).is_some_and(|path| path.exists())
    }) {
        return;
    }
    if let Ok(mut state) = crate::workflow::load_checkpoint(cwd, wf_id) {
        if state.timeout_event.is_none() {
            if let Some(receipt) = state.timeout_receipt.as_ref().filter(|r| {
                r.session_id == session && r.policy.original_wf_id == wf_id && r.answer.is_none()
            }) {
                state.timeout_event = lookup(&receipt.choice_id);
            }
        }
        if let Err(error) = restore_decision(cwd, Some(session), wf_id, &state) {
            tracing::warn!(%wf_id, %error, "could not restore session decision");
        }
    }
}

fn retry_deliveries(cwd: &Path, session: &str) {
    let Ok(entries) = std::fs::read_dir(delivery_dir(cwd)) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") { continue; }
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        if std::fs::read(&path).ok().and_then(|data| serde_json::from_slice::<String>(&data).ok())
            .as_deref() != Some(session) { continue; }
        if let Ok(state) = crate::workflow::load_checkpoint(cwd, id) {
            if let Err(error) = restore_decision(cwd, Some(session), id, &state) {
                tracing::warn!(wf_id = id, %error, "could not restore pending workflow decision");
            }
        }
    }
}

pub(crate) fn persist_timeout(
    cwd: &Path,
    session_id: &str,
    wf_id: &str,
    can_resume: bool,
    parallel_resume: bool,
    write_verification_step: Option<String>,
    command_review_step: Option<String>,
    retries: &[StepTimeoutRetry],
    event: &crate::controller::ChatEvent,
) -> std::io::Result<()> {
    let crate::controller::ChatEvent::ChoiceRequested { choice_id, question, role_id, .. } = event else {
        return Err(std::io::Error::other("expected a timeout choice"));
    };
    let path = path_for(cwd, choice_id).ok_or_else(|| std::io::Error::other("invalid timeout choice ID"))?;
    let event_json = crate::event_json::chat_event_to_frontend_json(event)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let grants = if can_resume { retries } else { &[] };
    let record = PendingAsk {
        choice_id: choice_id.clone(),
        session_id: session_id.to_string(),
        wf_id: wf_id.to_string(),
        role_id: role_id.clone(),
        question: question.clone(),
        event_json,
        created_at: now_secs(),
        answer: None,
        partial_answers: Default::default(),
        recovery_done: false,
        timeout: Some(TimeoutDecision { original_wf_id: wf_id.to_string(), can_resume, parallel_resume, write_verification_step, command_review_step, analysis: None,
            step_retry: grants.first().cloned(),
            additional_step_retries: grants.get(1..).unwrap_or_default().to_vec(),
        }),
    };
    // The run owns its first decision. Save the requirement even if the
    // pending directory cannot be opened, so a later resume cannot skip it.
    let state = crate::workflow::load_checkpoint(cwd, wf_id).map_err(std::io::Error::other)?;
    if state.timeout_receipt.is_some() || path.exists() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "超时处置记录已存在"));
    }
    let receipt = TimeoutReceipt::from_record(&record).expect("timeout record");
    // Reserve delivery first so a crash after the checkpoint append is discoverable.
    let marker = create_record(&delivery_path(cwd, wf_id), &session_id);
    if marker.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) {
        return marker;
    }
    crate::workflow::record_timeout_receipt(cwd, wf_id, receipt, Some(record.event_json.clone()))?;
    if let Err(error) = marker {
        tracing::warn!(%wf_id, %error, "could not index workflow decision");
    }
    publish_decision(cwd, &record)
}

fn open_timeout(cwd: &Path, choice_id: &str) -> std::io::Result<PendingAsk> {
    let record = load(cwd, choice_id)
        .filter(|rec| rec.timeout.is_some() && rec.answer.is_none() && !rec.recovery_done)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::WouldBlock, "超时决定已处理"))?;
    if check_timeout_policy(cwd, &record)?.is_some_and(|receipt| receipt.answer.is_some()) {
        return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "超时决定已提交"));
    }
    Ok(record)
}

/// Verify current files and recover saved tool replies without starting a run.
pub fn verify_timeout_writes(cwd: &Path, choice_id: &str) -> std::io::Result<usize> {
    let _guard = lock_recovery(cwd)?;
    let mut record = open_timeout(cwd, choice_id)?;
    let timeout = record.timeout.as_mut().ok_or_else(|| std::io::Error::other("无超时决定"))?;
    let step = timeout.write_verification_step.as_deref()
        .ok_or_else(|| std::io::Error::other("此工作流暂不支持写入核实后续跑"))?;
    let verified = crate::tool_effects::verify_writes_for_resume(cwd, &record.wf_id, step)?;
    timeout.can_resume = true;
    let mut event: serde_json::Value = serde_json::from_str(&record.event_json)?;
    let options = event["options"].as_array_mut()
        .ok_or_else(|| std::io::Error::other("无效的超时选择"))?;
    if !options.iter().any(|option| option["label"] == "从断点继续") {
        options.insert(0, serde_json::json!({"label": "从断点继续"}));
    }
    let question = event["question"].as_str().unwrap_or_default()
        .replace("可先核实写入，再决定是否继续。", "已核实写入，可从保存的工具结果继续。");
    event["question"] = serde_json::Value::String(question.clone());
    record.question = question;
    record.event_json = serde_json::to_string(&event)?;
    write_record(&path_for(cwd, choice_id).expect("loaded choice ID"), &record)?;
    Ok(verified)
}

/// Record the operator's disposition and preserve the original call result.
pub fn confirm_timeout_command(cwd: &Path, choice_id: &str) -> std::io::Result<()> {
    let _guard = lock_recovery(cwd)?;
    let mut record = open_timeout(cwd, choice_id)?;
    let timeout = record.timeout.as_mut().ok_or_else(|| std::io::Error::other("无超时决定"))?;
    let step = timeout.command_review_step.as_deref()
        .ok_or_else(|| std::io::Error::other("此超时记录不支持人工处置后续跑"))?;
    let mut event: serde_json::Value = serde_json::from_str(&record.event_json)?;
    let options = event["options"].as_array_mut()
        .ok_or_else(|| std::io::Error::other("无效的超时选择"))?;
    options.retain(|option| option["label"] != "已核实命令影响");
    if !options.iter().any(|option| option["label"] == "从断点继续") {
        options.insert(0, serde_json::json!({"label": "从断点继续"}));
    }
    let question = event["question"].as_str().unwrap_or_default()
        .replace("请人工核实并处置命令影响。确认后可仅总结现有结果，续跑不会执行工具。",
            "已记录人工处置。继续时只会总结现有结果，所有工具已禁用。");
    event["question"] = serde_json::Value::String(question.clone());
    crate::tool_effects::reconcile_command(cwd, &record.wf_id, step)?;
    timeout.can_resume = true;
    record.question = question;
    record.event_json = serde_json::to_string(&event)?;
    write_record(&path_for(cwd, choice_id).expect("loaded timeout choice"), &record)
}

pub fn save_timeout_analysis(cwd: &Path, choice_id: &str, analysis: &str) -> std::io::Result<()> {
    let _guard = lock_recovery(cwd)?;
    let mut record = open_timeout(cwd, choice_id)?;
    record.timeout.as_mut().ok_or_else(|| std::io::Error::other("无超时决定"))?
        .analysis = Some(analysis.to_string());
    let mut event: serde_json::Value = serde_json::from_str(&record.event_json)?;
    event["document_markdown"] = serde_json::Value::String(analysis.to_string());
    record.event_json = serde_json::to_string(&event)?;
    write_record(&path_for(cwd, choice_id).expect("loaded choice ID"), &record)
}

#[derive(Default)]
pub(crate) struct ResumeDecisions {
    pub(crate) answers: Vec<PendingAsk>,
    pub(crate) verified_steps: std::collections::HashSet<String>,
    pub(crate) parallel: bool,
}

fn timeout_block(rec: &PendingAsk, wf_id: &str) -> Option<&'static str> {
    if rec.timeout.as_ref()?.original_wf_id != wf_id {
        return None;
    }
    if rec.wf_id != wf_id {
        return Some("此检查点已有后继运行");
    }
    match rec.answer.as_deref() {
        Some("continue") => None,
        Some("abort") => Some("用户已中止此运行"),
        _ => Some("运行正在等待超时处置决定"),
    }
}

pub fn timeout_resume_block(cwd: &Path, session_id: &str, wf_id: &str) -> Option<&'static str> {
    records_for_session(cwd, session_id).iter().find_map(|rec| timeout_block(rec, wf_id))
}

/// Match by checkpoint even for CLI callers and legacy checkpoints without a
/// session ID. Only the owning session can consume an outstanding answer.
pub fn resume_choices(
    cwd: &Path,
    session_id: Option<&str>,
    wf_id: &str,
    state: &crate::workflow::CheckpointState,
) -> Result<Vec<PendingAsk>, String> {
    Ok(resume_decisions(cwd, session_id, wf_id, state)?.answers)
}

pub(crate) fn resume_decisions(
    cwd: &Path,
    session_id: Option<&str>,
    wf_id: &str,
    state: &crate::workflow::CheckpointState,
) -> Result<ResumeDecisions, String> {
    crate::workflow::validate_checkpoint_id(wf_id)?;
    restore_decision(cwd, session_id, wf_id, state)
        .map_err(|error| format!("无法恢复超时处置待办：{error}"))?;
    let records = matching_records(cwd, Some(wf_id), |rec| {
        rec.wf_id == wf_id || rec.timeout.as_ref().is_some_and(|t| t.original_wf_id == wf_id)
    }).map_err(|error| format!("无法读取工作流待办记录：{error}"))?;
    // Check after scanning: a concurrent handoff can move the records away
    // during the scan. An empty result must not authorize the old checkpoint.
    for path in [handoff_path(cwd, wf_id), crate::workflow::retirement_path(cwd, wf_id)] {
        if path.try_exists().map_err(|error| format!("无法检查工作流续跑位置：{error}"))? {
            return Err("此检查点已有后继运行".into());
        }
    }
    if let Some(source) = &state.recovery_source {
        source.verify(cwd, wf_id, state, &records)
            .map_err(|error| format!("无法核实工作流问答转交：{error}"))?;
    }
    if let Some(receipt) = &state.timeout_receipt {
        let mut decisions = records.iter().filter(|rec| rec.timeout.as_ref()
            .is_some_and(|t| t.original_wf_id == wf_id));
        if !decisions.next().is_some_and(|rec| {
            rec.wf_id == wf_id && receipt.matches(rec)
                && rec.recovery_done == (rec.answer.as_deref() == Some("abort"))
        }) || decisions.next().is_some() {
            return Err("超时处置记录缺失或与检查点不匹配".into());
        }
    }
    if let Some(reason) = records.iter().find_map(|rec| timeout_block(rec, wf_id)) {
        return Err(reason.into());
    }
    let mut decisions = ResumeDecisions::default();
    for rec in records {
        if let Some(timeout) = &rec.timeout {
            if timeout.original_wf_id != wf_id && (state.timeout_receipt.is_some()
                || state.recovery_source.as_ref().is_some_and(|s| s.timeouts.is_some()))
                && !state.recovery_source.as_ref().is_some_and(|s| s.choices.contains(&rec.choice_id))
            {
                return Err("超时处置记录不属于此检查点".into());
            }
            if rec.answer.as_deref() == Some("continue") {
                decisions.parallel |= timeout.parallel_resume;
                decisions.verified_steps.extend(timeout.write_verification_step.iter().cloned());
            }
        }
        if rec.recovery_done {
            continue;
        }
        if rec.answer.is_none() {
            if !state.has_answer(&rec.question) {
                return Err("工作流正在等待用户回答，请先在原会话中完成问答".into());
            }
        } else if Some(rec.session_id.as_str()) != session_id {
            return Err("工作流有待恢复的用户决定，请在原会话中续跑".into());
        } else {
            decisions.answers.push(rec);
        }
    }
    Ok(decisions)
}

/// 落盘一条**非阻塞弹框**快照（fire-and-forget 的 ask、`PlanProposed`）。
///
/// 与 [`persist`] 的区别：没有 `wf_id`（落空字符串），因为这类弹框不
/// 属于任何 workflow checkpoint、也不需要续跑。存在的唯一理由是让
/// **进程重启后用户仍能看到还没处理的弹框** —— 在此之前它们的唯一
/// 副本是 [`crate::choice`] 的 `PROMPTS` 内存表，服务器一重启就永久
/// 消失，用户既没看到也无从补救。
///
/// `session_id` 为空时跳过（无从归属，补发时也筛不出来）。
pub fn persist_prompt(cwd: &Path, choice_id: &str, session_id: &str, event_json: &str) {
    if session_id.is_empty() {
        return;
    }
    let Some(path) = path_for_prompt(cwd, choice_id, session_id) else {
        tracing::warn!(choice_id, "非阻塞弹框 id 不合法，跳过落盘");
        return;
    };
    let rec = PendingAsk {
        choice_id: choice_id.to_string(),
        session_id: session_id.to_string(),
        // 空 = 非阻塞弹框标记，load_for_session 据此跳过 checkpoint 校验。
        wf_id: String::new(),
        role_id: String::new(),
        question: String::new(),
        event_json: event_json.to_string(),
        created_at: now_secs(),
        answer: None,
        partial_answers: Default::default(),
        recovery_done: false,
        timeout: None,
    };
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir(cwd))?;
        let json = serde_json::to_string(&rec)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(&path, json)
    };
    if let Err(e) = write() {
        tracing::warn!(choice_id, error = %e, "非阻塞弹框落盘失败（不影响本进程内回答）");
    }
}

/// 读一条挂起记录（不删）。
pub fn load(cwd: &Path, choice_id: &str) -> Option<PendingAsk> {
    let path = path_for(cwd, choice_id)?;
    let raw = std::fs::read_to_string(path).ok()?;
    let mut record = serde_json::from_str(&raw).ok()?;
    follow_handoffs(cwd, &mut record).ok()?;
    Some(record)
}

/// Store the first orphan answer and leave its recovery intent on disk.
pub fn accept_answer(
    cwd: &Path,
    choice_id: &str,
    question_id: Option<&str>,
    answer: &str,
) -> std::io::Result<Option<PendingAsk>> {
    let _guard = lock_recovery(cwd)?;
    let Some(mut rec) = load(cwd, choice_id).filter(|rec| !rec.wf_id.is_empty()) else {
        return Ok(None);
    };
    if let Some(timeout) = &rec.timeout {
        if question_id.is_some() || !matches!(answer, "continue" | "abort")
            || (answer == "continue" && !timeout.can_resume)
        {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "该超时操作不可用"));
        }
        if rec.answer.as_deref().is_some_and(|saved| saved != answer) {
            return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "超时决定已提交"));
        }
        let saved = if rec.answer.is_none() {
            let receipt = check_timeout_policy(cwd, &rec)?;
            if receipt.as_ref().and_then(|r| r.answer.as_deref()).is_some_and(|a| a != answer) {
                return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "超时决定已提交"));
            }
            receipt
        } else {
            None
        };
        if rec.answer.is_none() && answer == "continue" {
            if let Some(step) = &timeout.command_review_step {
                if crate::tool_effects::reconciled_command_step(cwd, &rec.wf_id)?.as_ref() != Some(step) {
                    return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "命令人工处置记录未完成"));
                }
            }
            if let Some(step) = &timeout.write_verification_step {
                crate::tool_effects::verify_writes_for_resume(cwd, &rec.wf_id, step)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::WouldBlock, error))?;
            }
        }
        if rec.answer.is_none() {
            rec.answer = Some(answer.to_string());
            rec.recovery_done = answer == "abort";
            // If updating the UI file fails, retrying the same decision can
            // finish the write, but a different decision cannot replace it.
            if saved.is_none_or(|receipt| receipt.answer.is_none()) {
                let receipt = TimeoutReceipt::from_record(&rec).expect("timeout record");
                crate::workflow::record_timeout_receipt(cwd, &rec.wf_id, receipt, None)?;
            }
            write_record(&path_for(cwd, choice_id).expect("loaded choice id"), &rec)?;
            if rec.recovery_done {
                for mut related in records_for_session(cwd, &rec.session_id) {
                    if related.wf_id == rec.wf_id && related.timeout.is_none() {
                        related.recovery_done = true;
                        if let Some(path) = path_for(cwd, &related.choice_id) {
                            if let Err(error) = write_record(&path, &related) {
                                tracing::warn!(choice_id = %related.choice_id, %error, "could not retire choice on workflow abort");
                            }
                        }
                    }
                }
            }
        }
        return Ok(Some(rec));
    }
    if rec.answer.is_none() {
        if let Some(question_id) = question_id {
            let event: serde_json::Value = serde_json::from_str(&rec.event_json)?;
            let expected: Vec<_> = event["questions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|question| question["id"].as_str())
                .collect();
            if expected.is_empty() || !expected.contains(&question_id) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unknown question ID",
                ));
            }
            rec.partial_answers
                .entry(question_id.to_string())
                .or_insert_with(|| answer.to_string());
            if expected
                .iter()
                .all(|id| rec.partial_answers.contains_key(*id))
            {
                rec.answer = Some(
                    expected
                        .iter()
                        .enumerate()
                        .map(|(index, id)| format!("{}. {}", index + 1, rec.partial_answers[*id]))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
        } else {
            rec.answer = Some(answer.to_string());
        }
        write_record(&path_for(cwd, choice_id).expect("loaded choice id"), &rec)?;
    }
    Ok(Some(rec))
}

// A published successor is not runnable until the source names it as the
// winner. Keep the expected IDs independently of the mutable pending records.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecoverySource {
    wf_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeouts: Option<Vec<TimeoutReceipt>>,
    choices: Vec<String>,
}

impl RecoverySource {
    pub(crate) fn from_records(records: &[PendingAsk]) -> Option<Self> {
        Some(Self {
            wf_id: records.first()?.wf_id.clone(),
            timeouts: Some(records.iter().filter_map(TimeoutReceipt::from_record).collect()),
            choices: records.iter().map(|rec| rec.choice_id.clone()).collect(),
        })
    }

    fn verify(
        &self, cwd: &Path, successor: &str, state: &crate::workflow::CheckpointState,
        records: &[PendingAsk],
    ) -> std::io::Result<()> {
        crate::workflow::validate_checkpoint_id(&self.wf_id).map_err(std::io::Error::other)?;
        // A crash between committing the handoff and retiring the source
        // leaves just the handoff. If both survived they must agree.
        match std::fs::read_to_string(crate::workflow::retirement_path(cwd, &self.wf_id)) {
            Ok(id) if id != successor => return Err(std::io::Error::other("原检查点指向其他运行")),
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let bytes = std::fs::read(handoff_path(cwd, &self.wf_id))?;
        let link: Handoff = serde_json::from_slice(&bytes)?;
        if link.successor != successor || self.choices.is_empty() || link.choices != self.choices {
            return Err(std::io::Error::other("后继运行或待办编号不匹配"));
        }
        if let Some(expected) = &self.timeouts {
            let actual: Vec<_> = records.iter().filter(|rec| self.choices.contains(&rec.choice_id))
                .filter_map(TimeoutReceipt::from_record).collect();
            if &actual != expected {
                return Err(std::io::Error::other("超时处置策略与转交记录不匹配"));
            }
        }
        for id in &self.choices {
            if !records.iter().any(|rec| {
                rec.choice_id == *id && rec.wf_id == successor
                    && rec.session_id == link.session_id && state.matches_recovery(rec)
            }) {
                return Err(std::io::Error::other(format!("待办 {id} 缺失或与检查点不匹配")));
            }
        }
        Ok(())
    }
}

// One immutable file moves every accepted answer together. The original
// checkpoint stays retired even after the successor itself has been resumed.
#[derive(Serialize, Deserialize)]
struct Handoff {
    session_id: String,
    successor: String,
    choices: Vec<String>,
}

fn handoff_path(cwd: &Path, id: &str) -> PathBuf {
    dir(cwd).join(format!("{id}.handoff"))
}

#[derive(Serialize, Deserialize)]
struct ClosedChoices {
    session_id: String,
    choices: Vec<String>,
}

fn closed_path(cwd: &Path, id: &str) -> PathBuf {
    dir(cwd).join(format!("{id}.closed"))
}

fn follow_handoffs(cwd: &Path, rec: &mut PendingAsk) -> std::io::Result<()> {
    if rec.answer.is_none() || rec.recovery_done {
        return Ok(());
    }
    let mut seen = std::collections::HashSet::new();
    loop {
        if crate::workflow::validate_checkpoint_id(&rec.wf_id).is_err() || !seen.insert(rec.wf_id.clone()) {
            return Err(std::io::Error::other("无效的工作流续跑位置"));
        }
        match std::fs::read(closed_path(cwd, &rec.wf_id)) {
            Ok(bytes) => {
                let closed: ClosedChoices = serde_json::from_slice(&bytes)?;
                if closed.session_id == rec.session_id && closed.choices.contains(&rec.choice_id) {
                    rec.recovery_done = true;
                    return Ok(());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let bytes = match std::fs::read(handoff_path(cwd, &rec.wf_id)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let handoff: Handoff = serde_json::from_slice(&bytes)?;
        if handoff.session_id != rec.session_id || !handoff.choices.contains(&rec.choice_id) {
            return Err(std::io::Error::other("工作流续跑记录与待办不匹配"));
        }
        rec.wf_id = handoff.successor;
    }
}

pub(crate) fn advance_recoveries(
    cwd: &Path, records: &[PendingAsk], successor: &str,
) -> std::io::Result<()> {
    let _guard = lock_for_workflow(cwd)?;
    let Some(first) = records.first() else { return Ok(()) };
    if crate::workflow::validate_checkpoint_id(&first.wf_id).is_err()
        || crate::workflow::validate_checkpoint_id(successor).is_err()
        || first.wf_id == successor
    {
        return Err(std::io::Error::other("无效的工作流续跑位置"));
    }
    for expected in records {
        let current = load(cwd, &expected.choice_id);
        if !current.is_some_and(|rec| {
            rec.wf_id == first.wf_id && rec.session_id == first.session_id
                && rec.choice_id == expected.choice_id && !rec.recovery_done
                && rec.answer.is_some() && rec.answer == expected.answer
                && TimeoutReceipt::from_record(&rec) == TimeoutReceipt::from_record(expected)
        }) {
            return Err(std::io::Error::other("待办已变更，无法转交给后继运行"));
        }
    }
    let handoff = Handoff {
        session_id: first.session_id.clone(),
        successor: successor.into(),
        choices: records.iter().map(|rec| rec.choice_id.clone()).collect(),
    };
    create_record(&handoff_path(cwd, &first.wf_id), &handoff)
}

// Close the answers consumed by this run in one publication. A timeout
// decision just issued by this run belongs to its next recovery, even when
// the user answers before the current runner finishes shutting down.
pub(crate) fn finish_recoveries(cwd: &Path, session_id: &str, wf_id: &str) -> std::io::Result<()> {
    crate::workflow::validate_checkpoint_id(wf_id).map_err(std::io::Error::other)?;
    let choices: Vec<_> = matching_records(cwd, Some(wf_id), |rec| {
        rec.session_id == session_id && rec.wf_id == wf_id && !rec.recovery_done
            && rec.answer.is_some()
            && rec.timeout.as_ref().is_none_or(|t| t.original_wf_id != wf_id)
    })?.into_iter().map(|rec| rec.choice_id).collect();
    if choices.is_empty() {
        return Ok(());
    }
    create_record(&closed_path(cwd, wf_id), &ClosedChoices {
        session_id: session_id.into(), choices,
    })
}

/// 删掉一条挂起记录（幂等）。答案送达（活着的 run）或补写进 checkpoint
/// （孤儿恢复）之后调用。
pub fn remove(cwd: &Path, choice_id: &str) {
    let Some(_guard) = lock_cleanup(cwd) else { return };
    remove_locked(cwd, choice_id);
}

pub(crate) fn remove_unanswered(cwd: &Path, choice_id: &str) {
    let Some(_guard) = lock_cleanup(cwd) else { return };
    if load(cwd, choice_id).is_some_and(|rec| rec.answer.is_none()) {
        remove_locked(cwd, choice_id);
    }
}

fn remove_locked(cwd: &Path, choice_id: &str) {
    if let Some(path) = path_for(cwd, choice_id) {
        let _ = std::fs::remove_file(path);
    }
}

/// 删掉某个 session 名下所有挂起记录（session 被删除时调用）。
///
/// 记录是按 `session_id` 归属被 [`load_for_session`] 读回来补发弹框的，
/// session 都没了还留着，它们既补不到任何地方，又会一直躺在盘上。
pub fn remove_for_session(cwd: &Path, session_id: &str) {
    let Some(_guard) = lock_cleanup(cwd) else { return };
    let Ok(rd) = std::fs::read_dir(dir(cwd)) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if matches!(path.extension().and_then(|s| s.to_str()), Some("handoff" | "closed")) {
            if std::fs::read(&path).ok().and_then(|data| serde_json::from_slice::<ClosedChoices>(&data).ok())
                .is_some_and(|link| link.session_id == session_id)
            {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let matches = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<PendingAsk>(&raw).ok())
            .is_some_and(|rec| rec.session_id == session_id);
        if matches {
            let _ = std::fs::remove_file(&path);
        }
    }
}

// A role-local ID may repeat. Check the owner in the record itself,
// including legacy filenames without a session suffix.
fn owned_prompt_files<'a>(
    cwd: &'a Path, choice_id: &'a str, session_id: &'a str,
) -> impl Iterator<Item = (PathBuf, PendingAsk)> + 'a {
    path_for_prompt(cwd, choice_id, session_id).into_iter()
        .flat_map(move |path| [path, dir(cwd).join(format!("{choice_id}.prompt.json"))])
        .filter_map(move |file| {
            std::fs::read(&file).ok()
                .and_then(|bytes| serde_json::from_slice::<PendingAsk>(&bytes).ok())
                .filter(|rec| rec.wf_id.is_empty() && rec.session_id == session_id && rec.choice_id == choice_id)
                .map(|rec| (file, rec))
        })
}

pub fn has_session_prompt(cwd: &Path, choice_id: &str, session_id: &str) -> bool {
    owned_prompt_files(cwd, choice_id, session_id).next().is_some()
}

/// A plain choice with a matching ID is not a second plan proposal.
pub fn has_session_plan(cwd: &Path, plan_id: &str, session_id: &str) -> bool {
    plan_requires_outline(cwd, plan_id, session_id).is_some()
}

fn plan_event(rec: &PendingAsk) -> Option<serde_json::Value> {
    let event: serde_json::Value = serde_json::from_str(&rec.event_json).ok()?;
    (event["type"] == "PlanProposed" && event["plan_id"] == rec.choice_id).then_some(event)
}

/// Remove only matching proposals, never a choice sharing a legacy ID.
pub fn remove_session_plan(cwd: &Path, plan_id: &str, session_id: &str) {
    for (file, rec) in owned_prompt_files(cwd, plan_id, session_id) {
        if plan_event(&rec).is_some() {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// None means no matching pending proposal. A legacy proposal has no flag.
pub fn plan_requires_outline(cwd: &Path, plan_id: &str, session_id: &str) -> Option<bool> {
    session_plan_event(cwd, plan_id, session_id).map(|event| event["requires_outline"] == true)
}

/// The original pending proposal, scoped and filtered like prompt replay.
pub fn session_plan_event(cwd: &Path, plan_id: &str, session_id: &str) -> Option<serde_json::Value> {
    owned_prompt_files(cwd, plan_id, session_id).find_map(|(_, rec)| {
        if rec.answer.is_some() || rec.recovery_done
            || now_secs().saturating_sub(rec.created_at) > MAX_AGE_SECS
        {
            return None;
        }
        plan_event(&rec)
    })
}

pub fn remove_session_prompt(cwd: &Path, choice_id: &str, session_id: &str) {
    for (file, _) in owned_prompt_files(cwd, choice_id, session_id) {
        let _ = std::fs::remove_file(file);
    }
}

/// 删掉一条**非阻塞弹框**落盘记录（幂等）。用户处理完弹框
/// （提交 / 跳过 / 导入清单）后调用。
///
/// 与 [`remove`] 分开：两者文件名不同（见 [`path_for_prompt`]），
/// 混用会误删另一类记录。
///
/// 仅用于不带会话信息的旧调用方，按 choice_id 清理全部变体。旧版无 sid 文件名
/// （`{choice_id}.prompt.json`）一并清掉，免得重启后冒出僵尸弹框。
pub fn remove_prompt(cwd: &Path, choice_id: &str) {
    if !safe_id(choice_id) {
        return;
    }
    // 旧版无 sid 文件名。
    let _ = std::fs::remove_file(dir(cwd).join(format!("{choice_id}.prompt.json")));
    // 新版带 sid 文件名：抹掉该 choice_id 的全部 session 变体。
    let prefix = format!("{choice_id}.");
    if let Ok(rd) = std::fs::read_dir(dir(cwd)) {
        for entry in rd.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(&prefix) && name.ends_with(".prompt.json") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn records_for_session(cwd: &Path, session_id: &str) -> Vec<PendingAsk> {
    matching_records(cwd, None, |rec| rec.session_id == session_id).unwrap_or_default()
}

fn matching_records(
    cwd: &Path,
    resume_id: Option<&str>,
    matches: impl Fn(&PendingAsk) -> bool,
) -> std::io::Result<Vec<PendingAsk>> {
    let rd = match std::fs::read_dir(dir(cwd)) {
        Ok(rd) => rd,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut out: Vec<PendingAsk> = Vec::new();
    for entry in rd {
        let entry = entry?;
        if entry.path().extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        // A broken decision for this run must not silently authorize a retry.
        // Unrelated sessions can still load their own records.
        let name = entry.file_name();
        let decision = name.to_str().and_then(|name| name.strip_suffix(".json"))
            .and_then(|id| id.strip_prefix("timeout-").or_else(|| id.strip_prefix("book-review-")))
            .filter(|id| Some(*id) == resume_id);
        let mut rec = match std::fs::read(entry.path()).and_then(|bytes| {
            serde_json::from_slice::<PendingAsk>(&bytes).map_err(std::io::Error::other)
        }) {
            Ok(rec) => rec,
            Err(error) if decision.is_some() => return Err(error),
            Err(_) => continue,
        };
        if let Some(id) = decision {
            if rec.timeout.as_ref().is_none_or(|t| t.original_wf_id != id) {
                return Err(std::io::Error::other("工作流处置记录与检查点不匹配"));
            }
        }
        if let Err(error) = follow_handoffs(cwd, &mut rec) {
            if resume_id == Some(rec.wf_id.as_str()) {
                return Err(error);
            }
            continue;
        }
        if !matches(&rec) {
            continue;
        }
        out.push(rec);
    }
    out.sort_by(|a, b| a.choice_id.cmp(&b.choice_id));
    Ok(out)
}

/// 本 session 仍需要补发的挂起 ask，按 `choice_id` 稳定排序。
///
/// 过滤掉三类不该再弹的：
/// - 太老的非阻塞弹框（见 [`MAX_AGE_SECS`]）；
/// - checkpoint 文件已经不在的（run 的落盘被清了，续跑无从下手）；
/// - 问题已经有答案的 —— 这是**关键的自洽点**：无论答案是活着的 run
///   记的还是重启后补写的，它都会成为 checkpoint 里的一条 `Answer` 行，
///   于是这条挂起记录自动失效，不会重复弹给用户。
pub fn load_for_session(cwd: &Path, session_id: &str) -> Vec<PendingAsk> {
    retry_deliveries(cwd, session_id);
    let now = now_secs();
    records_for_session(cwd, session_id)
        .into_iter()
        .filter(|rec| {
            if rec.answer.is_some() || rec.recovery_done {
                return false;
            }
            // 非阻塞弹框（wf_id 空）：没有 checkpoint 可查，直接补发。
            // 它们的"答案"是下一条 user 消息，不需要续跑，但用户必须
            // 能重新看到——这正是进程重启后最容易永久丢失的一类。
            if rec.wf_id.is_empty() {
                return now.saturating_sub(rec.created_at) <= MAX_AGE_SECS;
            }
            match crate::workflow::load_checkpoint(cwd, &rec.wf_id) {
                Ok(state) => rec.timeout.is_some() || !state.has_answer(&rec.question),
                // checkpoint 没了/坏了 → 续跑不可能成功，别给用户一个点了
                // 没反应的按钮。
                Err(_) => false,
            }
        })
        .collect()
}

pub fn answered_for_session(cwd: &Path, session_id: &str) -> Vec<PendingAsk> {
    records_for_session(cwd, session_id)
        .into_iter()
        .filter(|rec| rec.answer.is_some() && !rec.recovery_done)
        .collect()
}

pub(crate) fn cancel_unanswered_run(cwd: &Path, session_id: &str, wf_id: &str) {
    let Some(_guard) = lock_cleanup(cwd) else { return };
    for rec in records_for_session(cwd, session_id) {
        if rec.wf_id == wf_id && rec.answer.is_none() {
            remove_locked(cwd, &rec.choice_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_decision_blocks_only_its_own_checkpoint() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        seed_checkpoint(cwd, "wf-test");
        let state = crate::workflow::load_checkpoint(cwd, "wf-test").unwrap();
        std::fs::create_dir_all(dir(cwd)).unwrap();
        for prefix in ["timeout", "book-review"] {
            let path = dir(cwd).join(format!("{prefix}-wf-test.json"));
            std::fs::write(&path, "{").unwrap();
            assert!(resume_choices(cwd, None, "wf-test", &state).unwrap_err().contains("待办记录"));
            std::fs::rename(path, dir(cwd).join(format!("{prefix}-other.json"))).unwrap();
            assert!(resume_choices(cwd, None, "wf-test", &state).unwrap().is_empty());
        }
    }

    #[test]
    fn interrupted_review_delivery_restores_only_the_original_unanswered_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let session = "ui-review";
        let wf = "wf-review";
        let id = "book-review-wf-review";
        seed_checkpoint(cwd, wf);
        let event = crate::controller::ChatEvent::ChoiceRequested {
            role_id: "book_outline".into(), choice_id: id.into(),
            question: "review?".into(), layout: "workflow-review".into(),
            wait: true, multi: false, allow_upload: false, options: vec![],
            document_path: String::new(), document_markdown: String::new(), questions: vec![],
        };
        let marker = delivery_path(cwd, wf);
        let path = path_for(cwd, id).unwrap();
        std::fs::write(dir(cwd), "blocked").unwrap();
        assert!(persist_timeout(cwd, session, wf, true, false, None, None, &[], &event).is_err());
        assert!(marker.exists());
        std::fs::remove_file(&marker).unwrap();
        std::fs::remove_file(dir(cwd)).unwrap();
        let state = crate::workflow::load_checkpoint(cwd, wf).unwrap();
        assert!(resume_choices(cwd, None, wf, &state).is_err());
        assert!(!path.exists());
        assert!(resume_choices(cwd, Some("other"), wf, &state).is_err());
        assert!(!path.exists());
        assert!(resume_choices(cwd, Some(session), wf, &state).unwrap_err().contains("等待超时处置决定"));
        assert!(!marker.exists());
        let record = load(cwd, id).unwrap();
        assert_eq!(record.event_json, crate::event_json::chat_event_to_frontend_json(&event).unwrap());

        // Simulate a crash after publishing the file but before deleting the index.
        create_record(&marker, &session).unwrap();
        accept_answer(cwd, id, None, "abort").unwrap();
        let saved = std::fs::read(&path).unwrap();
        assert!(load_for_session(cwd, session).is_empty());
        assert!(!marker.exists());
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert!(load(cwd, id).unwrap().recovery_done);
    }

    #[test]
    fn delivery_without_a_checkpoint_receipt_cannot_authorize_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        seed_checkpoint(cwd, "wf-orphan");
        create_record(&delivery_path(cwd, "wf-orphan"), &"ui-test").unwrap();
        let state = crate::workflow::load_checkpoint(cwd, "wf-orphan").unwrap();
        for session in [None, Some("ui-test"), Some("other")] {
            assert!(resume_choices(cwd, session, "wf-orphan", &state).unwrap_err().contains("缺少超时处置检查点"));
        }
        assert!(load_for_session(cwd, "ui-test").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn copied_file_descriptor_does_not_extend_recovery_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let held = lock_recovery(tmp.path()).unwrap();
        // Like an inherited file descriptor between fork and exec.
        let _copy = held.file.try_clone().unwrap();
        drop(held);
        let _next = lock_recovery(tmp.path()).unwrap();
    }

    #[test]
    fn timeout_answer_excludes_a_competing_process() {
        const CHILD: &str = "LATTE_TEST_TIMEOUT_ANSWER_DIR";
        let id = "timeout-wf-race";
        if let Some(root) = std::env::var_os(CHILD) {
            let cwd = Path::new(&root);
            let error = accept_answer(cwd, id, None, "abort").unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        seed_checkpoint(cwd, "wf-race");
        let event = crate::controller::ChatEvent::ChoiceRequested {
            role_id: "writer".into(), choice_id: id.into(),
            question: "retry?".into(), layout: "workflow-timeout".into(),
            wait: true, multi: false, allow_upload: false, options: vec![],
            document_path: String::new(), document_markdown: String::new(), questions: vec![],
        };
        std::fs::create_dir_all(dir(cwd)).unwrap();
        let lock = std::fs::File::create(dir(cwd).join(".recovery.lock")).unwrap();
        lock.lock().unwrap();
        // Another process is updating an unrelated prompt. This new decision
        // must still exist and block resume until the user answers.
        persist_timeout(cwd, "ui-race", "wf-race", true, false, None, None, &[], &event).unwrap();
        let state = crate::workflow::load_checkpoint(cwd, "wf-race").unwrap();
        assert!(resume_choices(cwd, None, "wf-race", &state).unwrap_err().contains("超时处置决定"));
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{}::timeout_answer_excludes_a_competing_process",
                module_path!().split_once("::").unwrap().1)])
            .env(CHILD, cwd).output().unwrap();
        drop(lock);
        assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stdout));
        assert!(load(cwd, id).unwrap().answer.is_none());
        let approved = accept_answer(cwd, id, None, "continue").unwrap().unwrap();
        assert_eq!(approved.answer.as_deref(), Some("continue"));
        finish_recoveries(cwd, "ui-race", "wf-race").unwrap();
        assert!(!load(cwd, id).unwrap().recovery_done);
        assert!(persist_timeout(cwd, "ui-race", "wf-race", true, false, None, None, &[], &event).is_err());
        assert!(accept_answer(cwd, id, None, "abort").is_err());
        assert!(accept_answer(cwd, id, None, "continue").is_ok());
        let state = crate::workflow::load_checkpoint(cwd, "wf-race").unwrap();
        assert_eq!(resume_choices(cwd, Some("ui-race"), "wf-race", &state).unwrap().len(), 1);
    }

    #[test]
    fn timeout_with_unknown_writes_cannot_resume_and_abort_is_persistent() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        seed_checkpoint(cwd, "wf-timeout");
        let event = crate::controller::ChatEvent::ChoiceRequested {
            role_id: "writer".into(), choice_id: "timeout-wf-timeout".into(),
            question: "write outcome unknown".into(), layout: "workflow-timeout".into(),
            wait: true, multi: false, allow_upload: false, options: vec![],
            document_path: String::new(), document_markdown: String::new(), questions: vec![],
        };
        persist_timeout(cwd, "ui-timeout-test", "wf-timeout", false, false, None, None, &[], &event).unwrap();
        assert!(accept_answer(cwd, "timeout-wf-timeout", None, "continue").is_err());
        assert_eq!(load_for_session(cwd, "ui-timeout-test").len(), 1);
        let aborted = accept_answer(cwd, "timeout-wf-timeout", None, "abort").unwrap().unwrap();
        assert!(aborted.recovery_done);
        assert!(answered_for_session(cwd, "ui-timeout-test").is_empty());
        assert!(load_for_session(cwd, "ui-timeout-test").is_empty());
        assert_eq!(timeout_resume_block(cwd, "ui-timeout-test", "wf-timeout"), Some("用户已中止此运行"));
        let state = crate::workflow::load_checkpoint(cwd, "wf-timeout").unwrap();
        assert_eq!(resume_choices(cwd, None, "wf-timeout", &state).unwrap_err(), "用户已中止此运行");
    }

    /// 造一个最小可用的 checkpoint（load_checkpoint 需要 meta 行）。
    fn seed_checkpoint(cwd: &Path, wf_id: &str) {
        let dir = cwd.join(".latte").join("workflow-runs");
        std::fs::create_dir_all(&dir).unwrap();
        let meta = serde_json::json!({
            "type": "meta", "wf_id": wf_id,
            "workflow_name": "design_and_plan", "topic": "主题", "started_at": 1,
        });
        std::fs::write(dir.join(format!("{wf_id}.jsonl")), format!("{meta}\n")).unwrap();
    }

    fn persist_one(cwd: &Path, choice_id: &str, sid: &str, wf_id: &str, question: &str) {
        persist(
            cwd,
            choice_id,
            sid,
            wf_id,
            "tutor",
            question,
            r#"{"type":"ChoiceRequested"}"#,
        ).unwrap();
    }

    #[test]
    fn round_trip_and_remove() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        seed_checkpoint(cwd, "wf-1");
        persist_one(cwd, "choice-tutor-0", "sess-a", "wf-1", " 选哪个？ ");

        let rec = load(cwd, "choice-tutor-0").expect("落盘的记录应读得回来");
        assert_eq!(rec.session_id, "sess-a");
        assert_eq!(rec.wf_id, "wf-1");
        // question 必须是 trim 后的：它要和 AnswerLog 的匹配键逐字一致。
        assert_eq!(rec.question, "选哪个？");

        remove(cwd, "choice-tutor-0");
        assert!(load(cwd, "choice-tutor-0").is_none());
        // 幂等。
        remove(cwd, "choice-tutor-0");
    }

    /// 按 session 隔离：A 会话的挂起 ask 不能弹到 B 会话里。
    #[test]
    fn load_for_session_scopes_by_session() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        seed_checkpoint(cwd, "wf-1");
        persist_one(cwd, "choice-tutor-0", "sess-a", "wf-1", "A 的问题");
        persist_one(cwd, "choice-tutor-1", "sess-b", "wf-1", "B 的问题");

        let a = load_for_session(cwd, "sess-a");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].question, "A 的问题");
        assert_eq!(load_for_session(cwd, "sess-b").len(), 1);
        assert!(load_for_session(cwd, "sess-c").is_empty());
    }

    /// 自洽点：答案一旦进了 checkpoint（活着的 run 记的，或重启后补写
    /// 的），这条挂起记录就自动失效 —— 否则用户会被要求重答同一题。
    #[test]
    fn answered_question_is_not_replayed() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        seed_checkpoint(cwd, "wf-1");
        persist_one(cwd, "choice-tutor-0", "sess-a", "wf-1", "选哪个？");
        assert_eq!(load_for_session(cwd, "sess-a").len(), 1);

        crate::workflow::record_answer_for_run(cwd, "wf-1", "tutor", "选哪个？", "A").unwrap();
        assert!(
            load_for_session(cwd, "sess-a").is_empty(),
            "已答过的问题不该再补发成弹框"
        );
        let state = crate::workflow::load_checkpoint(cwd, "wf-1").unwrap();
        assert!(resume_choices(cwd, None, "wf-1", &state).unwrap().is_empty());
    }

    /// checkpoint 没了 = 续跑不可能成功，不给用户一个点了没反应的按钮。
    #[test]
    fn missing_checkpoint_is_not_replayed() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        // 故意不建 checkpoint。
        persist_one(cwd, "choice-tutor-0", "sess-a", "wf-gone", "选哪个？");
        assert!(load_for_session(cwd, "sess-a").is_empty());
    }

    #[test]
    fn blocking_question_with_checkpoint_is_replayed_after_a_week() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        seed_checkpoint(cwd, "wf-1");
        persist_one(cwd, "choice-tutor-0", "sess-a", "wf-1", "选哪个？");
        // 手改 created_at 到 8 天前。
        let p = path_for(cwd, "choice-tutor-0").unwrap();
        let mut rec: PendingAsk =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        rec.created_at = now_secs() - (8 * 24 * 3600);
        std::fs::write(&p, serde_json::to_string(&rec).unwrap()).unwrap();

        assert_eq!(load_for_session(cwd, "sess-a").len(), 1);
    }

    #[test]
    fn cancellation_cleans_only_unanswered_dialogs() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        seed_checkpoint(cwd, "wf-1");
        for choice in ["answered", "pending"] {
            persist_one(cwd, choice, "sess-a", "wf-1", choice);
        }
        accept_answer(cwd, "answered", None, "A").unwrap().unwrap();
        remove_unanswered(cwd, "answered");
        remove_unanswered(cwd, "pending");
        cancel_unanswered_run(cwd, "sess-a", "wf-1");
        assert!(load(cwd, "pending").is_none());
        assert_eq!(load(cwd, "answered").unwrap().answer.as_deref(), Some("A"));
    }

    #[test]
    fn accepted_answer_survives_reload_and_keeps_first_selection() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        seed_checkpoint(cwd, "wf-1");
        persist_one(cwd, "choice-tutor-0", "sess-a", "wf-1", "选哪个？");
        accept_answer(cwd, "choice-tutor-0", None, "A")
            .unwrap()
            .unwrap();
        accept_answer(cwd, "choice-tutor-0", None, "B")
            .unwrap()
            .unwrap();
        assert!(load_for_session(cwd, "sess-a").is_empty());
        let records = answered_for_session(cwd, "sess-a");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].answer.as_deref(), Some("A"));
        advance_recoveries(cwd, &records, "wf-2").unwrap();
        assert_eq!(answered_for_session(cwd, "sess-a")[0].wf_id, "wf-2");
        finish_recoveries(cwd, "sess-a", "wf-2").unwrap();
        assert!(answered_for_session(cwd, "sess-a").is_empty());
    }

    #[test]
    fn handoff_keeps_answers_together_and_rejects_stale_owners() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        for id in ["wf-1", "wf-2", "wf-3"] {
            seed_checkpoint(cwd, id);
        }
        for choice in ["choice-a", "choice-b"] {
            persist_one(cwd, choice, "sess-a", "wf-1", choice);
            accept_answer(cwd, choice, None, "A").unwrap();
        }
        let resume = |id| {
            let state = crate::workflow::load_checkpoint(cwd, id).unwrap();
            resume_choices(cwd, Some("sess-a"), id, &state)
        };
        let first = resume("wf-1").unwrap();
        let mut stale = first.clone();
        stale[1].answer = Some("changed".into());
        assert!(advance_recoveries(cwd, &stale, "wf-2").is_err());
        assert_eq!(resume("wf-1").unwrap().len(), 2);
        advance_recoveries(cwd, &first, "wf-2").unwrap();
        assert!(advance_recoveries(cwd, &first, "wf-other").is_err());
        let next = resume("wf-2").unwrap();
        assert_eq!(next.len(), 2);
        advance_recoveries(cwd, &next, "wf-3").unwrap();
        finish_recoveries(cwd, "sess-a", "wf-2").unwrap();
        assert_eq!(resume("wf-3").unwrap().len(), 2);
        for id in ["wf-1", "wf-2"] {
            assert!(resume(id).unwrap_err().contains("已有后继运行"));
        }
        let held = lock_recovery(cwd).unwrap();
        finish_recoveries(cwd, "sess-a", "wf-3").unwrap();
        drop(held);
        assert!(answered_for_session(cwd, "sess-a").is_empty());
        assert!(resume("wf-1").is_err());
        remove_for_session(cwd, "sess-a");
        assert!(!handoff_path(cwd, "wf-1").exists());
        assert!(!closed_path(cwd, "wf-3").exists());
    }

    #[test]
    fn multi_question_answer_stays_pending_until_all_choices_arrive() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        seed_checkpoint(cwd, "wf-1");
        persist(
            cwd,
            "choice-tutor-0",
            "sess-a",
            "wf-1",
            "tutor",
            "两道题",
            r#"{"type":"ChoiceRequested","questions":[{"id":"q1"},{"id":"q2"}]}"#,
        ).unwrap();
        let first = accept_answer(cwd, "choice-tutor-0", Some("q2"), "B")
            .unwrap()
            .unwrap();
        assert!(first.answer.is_none());
        assert_eq!(load_for_session(cwd, "sess-a").len(), 1);
        let second = accept_answer(cwd, "choice-tutor-0", Some("q1"), "A")
            .unwrap()
            .unwrap();
        assert_eq!(second.answer.as_deref(), Some("1. A\n2. B"));
        assert!(load_for_session(cwd, "sess-a").is_empty());
    }

    /// 非阻塞弹框（fire-and-forget ask / PlanProposed）跨进程补发：
    /// 没有 wf_id、没有 checkpoint，但**必须**能被 load_for_session
    /// 捞出来 —— 这是进程重启后待办弹框唯一的存活路径。
    #[test]
    fn prompt_without_checkpoint_is_replayed() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        // 故意不建任何 checkpoint：非阻塞弹框本来就没有 run 可续。
        persist_prompt(
            cwd,
            "plan-manager-0",
            "sess-a",
            r#"{"type":"PlanProposed"}"#,
        );

        let out = load_for_session(cwd, "sess-a");
        assert_eq!(out.len(), 1, "非阻塞弹框应无条件补发（不查 checkpoint）");
        assert_eq!(out[0].choice_id, "plan-manager-0");
        assert!(out[0].wf_id.is_empty(), "非阻塞弹框的 wf_id 必须为空");
        assert_eq!(out[0].event_json, r#"{"type":"PlanProposed"}"#);
    }

    /// 非阻塞弹框按 session 隔离（与阻塞 ask 同规则）。
    #[test]
    fn prompt_scopes_by_session() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        persist_prompt(
            cwd,
            "plan-manager-0",
            "sess-a",
            r#"{"type":"PlanProposed"}"#,
        );
        persist_prompt(
            cwd,
            "choice-tutor-9",
            "sess-b",
            r#"{"type":"ChoiceRequested"}"#,
        );

        assert_eq!(load_for_session(cwd, "sess-a").len(), 1);
        assert_eq!(load_for_session(cwd, "sess-b").len(), 1);
        assert!(load_for_session(cwd, "sess-c").is_empty());
    }

    /// 实测事故回归（jemalloc 仓）：UI 会话与 CLI 会话在同一 cwd 并发，
    /// 双方 manager 都生成 `plan-manager-0` —— choice_id 只是「角色 +
    /// 序号」，撞 id 是常态。文件名不带 session_id 时后写覆盖先写，被
    /// 覆盖的 session 重启后永远找不回自己的待办弹框。
    #[test]
    fn prompt_same_choice_id_coexists_across_sessions() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        persist_prompt(
            cwd,
            "plan-manager-0",
            "sess-a",
            r#"{"type":"PlanProposed","n":1}"#,
        );
        persist_prompt(
            cwd,
            "plan-manager-0",
            "sess-b",
            r#"{"type":"PlanProposed","n":2}"#,
        );

        let a = load_for_session(cwd, "sess-a");
        let b = load_for_session(cwd, "sess-b");
        assert_eq!(a.len(), 1, "sess-a 的快照不能被 sess-b 覆盖");
        assert_eq!(b.len(), 1, "sess-b 的快照不能被 sess-a 覆盖");
        assert_eq!(a[0].event_json, r#"{"type":"PlanProposed","n":1}"#);
        assert_eq!(b[0].event_json, r#"{"type":"PlanProposed","n":2}"#);

        // 销账按 choice_id 抹掉全部变体（与内存表 PROMPTS 的全局销账
        // 语义一致），双方的记录都不再补发。
        remove_prompt(cwd, "plan-manager-0");
        assert!(load_for_session(cwd, "sess-a").is_empty());
        assert!(load_for_session(cwd, "sess-b").is_empty());
    }

    /// 旧版二进制留下的无 sid 文件名（`{choice_id}.prompt.json`）也要
    /// 能读回、并在销账时清掉——否则升级前的记录在重启后变僵尸弹框。
    #[test]
    fn legacy_prompt_filename_is_replayed_and_removed() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        let rec = PendingAsk {
            choice_id: "plan-manager-0".into(),
            session_id: "sess-a".into(),
            wf_id: String::new(),
            role_id: String::new(),
            question: String::new(),
            event_json: r#"{"type":"PlanProposed"}"#.into(),
            created_at: now_secs(),
            answer: None,
            partial_answers: Default::default(),
            recovery_done: false,
        timeout: None,
        };
        let legacy = cwd
            .join(".latte")
            .join("pending-asks")
            .join("plan-manager-0.prompt.json");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, serde_json::to_string(&rec).unwrap()).unwrap();

        assert_eq!(
            load_for_session(cwd, "sess-a").len(),
            1,
            "旧文件名仍应可读回"
        );
        remove_prompt(cwd, "plan-manager-0");
        assert!(!legacy.exists(), "销账必须清掉旧文件名");
        assert!(load_for_session(cwd, "sess-a").is_empty());
    }

    /// 销账后不再补发（用户已处理 → 下次刷新不该又冒出来）。
    #[test]
    fn dismissed_prompt_is_not_replayed() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        persist_prompt(
            cwd,
            "plan-manager-0",
            "sess-a",
            r#"{"type":"PlanProposed"}"#,
        );
        assert_eq!(load_for_session(cwd, "sess-a").len(), 1);

        remove_prompt(cwd, "plan-manager-0");
        assert!(load_for_session(cwd, "sess-a").is_empty());
        // 幂等。
        remove_prompt(cwd, "plan-manager-0");
    }

    /// 两类记录**互不干扰**：同一个 id 既有阻塞 ask 记录又有非阻塞
    /// 快照时，删掉一类不能动到另一类。
    ///
    /// 为什么必须测：`deliver_choice_answer` 先销账非阻塞快照、再读
    /// 阻塞记录来做断点续跑。若两者共用文件名，前一步会把后一步要读
    /// 的记录删掉，续跑直接失败。
    #[test]
    fn prompt_and_blocking_records_are_independent() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        seed_checkpoint(cwd, "wf-1");
        persist_one(
            cwd,
            "choice-manager-7",
            "sess-a",
            "wf-1",
            "怎么推 L1 改稿？",
        );
        persist_prompt(
            cwd,
            "choice-manager-7",
            "sess-a",
            r#"{"type":"ChoiceRequested"}"#,
        );

        // 删非阻塞那份，阻塞记录必须还在（续跑要用）。
        remove_prompt(cwd, "choice-manager-7");
        assert!(
            load(cwd, "choice-manager-7").is_some(),
            "删非阻塞快照不能动到阻塞 ask 的落盘记录"
        );

        // 反向：删阻塞那份，非阻塞快照不受影响。
        persist_prompt(
            cwd,
            "choice-manager-7",
            "sess-a",
            r#"{"type":"ChoiceRequested"}"#,
        );
        remove(cwd, "choice-manager-7");
        assert_eq!(
            load_for_session(cwd, "sess-a").len(),
            1,
            "删阻塞记录后非阻塞快照仍应补发"
        );
    }

    /// 没有 session_id 就无从归属，跳过落盘（CLI / 独立测试路径）。
    #[test]
    fn prompt_without_session_is_not_persisted() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        persist_prompt(cwd, "plan-manager-0", "", r#"{"type":"PlanProposed"}"#);
        assert!(load_for_session(cwd, "sess-a").is_empty());
        assert!(load_for_session(cwd, "").is_empty());
    }

    /// 路径穿越防护：choice_id 不可逃出 pending-asks 目录。
    #[test]
    fn rejects_unsafe_choice_id() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path();
        assert!(path_for(cwd, "../../etc/passwd").is_none());
        assert!(path_for(cwd, "a/b").is_none());
        assert!(path_for(cwd, "").is_none());
        assert!(path_for(cwd, "choice-tutor-0").is_some());
    }
}
