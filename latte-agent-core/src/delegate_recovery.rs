//! Durable recovery for top-level delegates with verifiable local effects.
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use latte_ai::models::{Message, Role as MessageRole};
use serde::{Deserialize, Serialize};

use crate::controller::{ChatEvent, ChoiceOption};
use crate::role::Role;
use crate::step_journal::{self, StepJournalCfg};

const KEY: &str = "delegate";
pub const CHOICE_PREFIX: &str = "delegate-resume-";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    Waiting(String),
    Result(String),
    Closed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DelegateRecovery {
    pub session_id: String,
    pub sub_id: String,
    pub role_id: String,
    pub task: String,
    fingerprint: Vec<u8>,
    attempt: u64,
    state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent: Option<ParentLink>,
    #[serde(default)]
    writes: bool,
}

pub struct Lease {
    pub record: DelegateRecovery,
    cwd: PathBuf,
    path: PathBuf,
    _lock: File,
}

const NATIVE_CALL_ID: &str = "native_tool_call_id";
pub(crate) const WAITING_RESULT: &str = "latte_delegate_waiting";

pub(crate) fn set_native_id(metadata: &mut Option<serde_json::Value>, id: &str) {
    if !id.is_empty() {
        let metadata = metadata.get_or_insert_with(|| serde_json::json!({}));
        metadata[NATIVE_CALL_ID] = id.into();
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ParentLink {
    turn: String,
    pub role_id: String,
    call_id: String,
}

#[derive(Serialize, Deserialize)]
struct ParentState {
    turn: String,
    checkpoint: Option<ParentCheckpoint>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ParentCheckpoint {
    pub link: ParentLink,
    pub context: Vec<Message>,
    pub exchange: Vec<Message>,
}

pub(crate) struct ParentTurn {
    pub id: String,
    _active: File,
}

fn parent_path(cwd: &Path, session: &str) -> io::Result<PathBuf> {
    Ok(directory(cwd, session)?.join("native-parent.json"))
}

fn save_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().expect("recovery directory"))?;
    serde_json::to_writer(&mut temp, value)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

pub(crate) fn begin_parent_turn(cwd: &Path, session: &str) -> io::Result<ParentTurn> {
    let path = parent_path(cwd, session)?;
    std::fs::create_dir_all(path.parent().expect("parent directory"))?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let active = lock(&path.with_file_name("native-parent-turn"))?;
    save_json(
        &path,
        &ParentState {
            turn: id.clone(),
            checkpoint: None,
        },
    )?;
    Ok(ParentTurn {
        id,
        _active: active,
    })
}

pub(crate) fn save_parent_call(
    cwd: &Path,
    session: &str,
    turn: &str,
    role: &str,
    call_id: &str,
    context: &[Message],
    exchange: &[Message],
) -> io::Result<()> {
    let checkpoint = ParentCheckpoint {
        link: ParentLink {
            turn: turn.into(),
            role_id: role.into(),
            call_id: call_id.into(),
        },
        context: context.to_vec(),
        exchange: exchange.to_vec(),
    };
    save_json(
        &parent_path(cwd, session)?,
        &ParentState {
            turn: turn.into(),
            checkpoint: Some(checkpoint),
        },
    )
}

pub(crate) fn clear_parent_call(cwd: &Path, session: &str, turn: &str) {
    if let Ok(path) = parent_path(cwd, session) {
        if !current_parent(cwd, session).is_some_and(|checkpoint| checkpoint.link.turn == turn) {
            return;
        }
        if let Err(error) = save_json(
            &path,
            &ParentState {
                turn: turn.into(),
                checkpoint: None,
            },
        ) {
            tracing::warn!(%error, "could not clear parent delegate checkpoint");
        }
    }
}

fn current_parent(cwd: &Path, session: &str) -> Option<ParentCheckpoint> {
    let path = parent_path(cwd, session).ok()?;
    serde_json::from_slice::<ParentState>(&std::fs::read(path).ok()?)
        .ok()?
        .checkpoint
}

pub(crate) fn parent_for_call(
    cwd: &Path,
    session: &str,
    metadata: Option<&serde_json::Value>,
) -> Option<ParentLink> {
    let id = metadata?.get(NATIVE_CALL_ID)?.as_str()?;
    let checkpoint = current_parent(cwd, session)?;
    (checkpoint.link.call_id == id).then_some(checkpoint.link)
}

pub(crate) fn parent_checkpoint(
    cwd: &Path,
    session: &str,
    link: &ParentLink,
) -> Option<ParentCheckpoint> {
    current_parent(cwd, session).filter(|checkpoint| &checkpoint.link == link)
}

fn parent_is_live(cwd: &Path, session: &str) -> bool {
    parent_path(cwd, session).is_ok_and(|path| {
        lock(&path.with_file_name("native-parent-turn"))
            .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
    })
}

impl ParentCheckpoint {
    pub(crate) fn complete_exchange(
        mut self,
        result: &str,
    ) -> Option<(Vec<Message>, step_journal::SavedStep)> {
        let assistant = self.exchange.last()?;
        let calls = assistant.tool_calls.as_deref()?;
        let [call] = calls else { return None };
        if assistant.role != MessageRole::Assistant
            || call.name != "delegate"
            || call.id != self.link.call_id
        {
            return None;
        }
        let output =
            serde_json::to_string_pretty(&serde_json::Value::String(result.into())).ok()?;
        self.exchange
            .push(Message::tool_result(call.id.clone(), output));
        Some((
            self.context,
            step_journal::SavedStep {
                prompt: String::new(),
                messages: self.exchange,
                tool_count: 1,
                tool_summaries: vec!["delegate → 已恢复原委派结果".into()],
            },
        ))
    }
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 180
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn directory(cwd: &Path, session: &str) -> io::Result<PathBuf> {
    if !safe_id(session) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid delegate session",
        ));
    }
    Ok(cwd.join(".latte/workflow-runs/delegates").join(session))
}

fn lock(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    file.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => io::Error::from(io::ErrorKind::WouldBlock),
        TryLockError::Error(error) => error,
    })?;
    Ok(file)
}

fn read_record(path: &Path, session: &str, sub_id: &str) -> io::Result<DelegateRecovery> {
    let record: DelegateRecovery = serde_json::from_slice(&std::fs::read(path)?)?;
    if record.session_id != session || record.sub_id != sub_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "delegate identity mismatch",
        ));
    }
    Ok(record)
}

fn fingerprint(role: &Role) -> Vec<u8> {
    let identity = serde_json::to_vec(&(&role.system_prompt, &role.allowed_tools))
        .expect("serializing role prompt and tool names");
    ring::digest::digest(&ring::digest::SHA256, &identity)
        .as_ref()
        .to_vec()
}

impl DelegateRecovery {
    pub fn choice_id(&self) -> String {
        format!("{CHOICE_PREFIX}{}-{}", self.sub_id, self.attempt)
    }

    pub fn reason(&self) -> &str {
        match &self.state {
            State::Running => "上次执行中断，子会话已不在运行。",
            State::Waiting(reason) => reason,
            State::Result(_) => "子委派已经完成，主会话可以接着处理原工具结果。",
            State::Closed => "",
        }
    }

    pub fn event(&self, cwd: &Path) -> ChatEvent {
        let checkpoint = if self.result().is_some() {
            "继续时将使用保存的子结果。"
        } else if self.saved(cwd).is_some() {
            "已保存工具往返，可以从最近的断点继续。"
        } else {
            "尚无完整工具往返。"
        };
        let blocked = self.writes
            && self.result().is_none()
            && crate::tool_effects::has_uncertain_operations(cwd, &self.root()).unwrap_or(true);
        let options: &[&str] = if blocked {
            &["中止", "让 Advisor 分析"]
        } else {
            &["从断点继续", "中止", "让 Advisor 分析"]
        };
        let effects = if blocked {
            "\n存在结果不明的写入，需先人工核实。"
        } else if self.writes && self.result().is_none() {
            "\n继续前会校验写入回执和目标文件。"
        } else {
            ""
        };
        ChatEvent::ChoiceRequested {
            role_id: self.role_id.clone(),
            choice_id: self.choice_id(),
            question: format!(
                "委派 {} 等待处理。{}\n{}{effects}\n任务：{}",
                self.role_id,
                self.reason(),
                checkpoint,
                self.task
            ),
            multi: false,
            layout: "delegate-timeout".into(),
            allow_upload: false,
            wait: true,
            options: options
                .iter()
                .copied()
                .map(|label| ChoiceOption {
                    label: label.into(),
                    ..Default::default()
                })
                .collect(),
            document_path: String::new(),
            document_markdown: String::new(),
            questions: Vec::new(),
        }
    }

    pub fn result(&self) -> Option<&str> {
        match &self.state {
            State::Result(result) => Some(result),
            _ => None,
        }
    }

    pub(crate) fn allows_writes(&self) -> bool {
        self.writes
    }

    pub(crate) fn verify_tools_for_resume(&self, cwd: &Path) -> io::Result<()> {
        if self.writes && self.result().is_none() {
            let root = self.root();
            if !crate::tool_effects::acknowledged_write_steps(cwd, &root)?.is_empty() {
                crate::tool_effects::verify_writes_for_resume(cwd, &root, KEY)?;
            }
            if crate::tool_effects::resume_block(cwd, &root)? {
                return Err(io::Error::other(
                    "存在结果不明或未进入检查点的写入，暂停委派续跑",
                ));
            }
        }
        Ok(())
    }

    fn root(&self) -> String {
        format!("delegate-{}", self.sub_id)
    }

    pub(crate) fn journal(&self, cwd: &Path) -> StepJournalCfg {
        StepJournalCfg {
            cwd: cwd.to_path_buf(),
            root: self.root(),
            key: KEY.into(),
            prompt: self.task.clone(),
        }
    }

    pub(crate) fn saved(&self, cwd: &Path) -> Option<step_journal::SavedStep> {
        step_journal::saved_step(cwd, &self.root(), KEY).filter(|saved| saved.prompt == self.task)
    }

    pub(crate) fn matches_role(&self, role: &Role) -> bool {
        self.role_id == role.id && self.fingerprint == fingerprint(role)
    }
}

impl Lease {
    pub(crate) fn create(
        cwd: &Path,
        session: &str,
        sub_id: &str,
        role: &Role,
        task: &str,
        parent: Option<ParentLink>,
    ) -> io::Result<Option<Self>> {
        if session.is_empty()
            || !role.allowed_tools.iter().all(|tool| {
                matches!(
                    tool.as_str(),
                    "read"
                        | "list"
                        | "search"
                        | "find"
                        | "grep"
                        | "code_graph"
                        | "code-graph"
                        | "write"
                )
            })
        {
            return Ok(None);
        }
        let dir = directory(cwd, session)?;
        if !safe_id(sub_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid delegate id",
            ));
        }
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{sub_id}.json"));
        let lease = Self {
            record: DelegateRecovery {
                session_id: session.into(),
                sub_id: sub_id.into(),
                role_id: role.id.clone(),
                task: task.into(),
                fingerprint: fingerprint(role),
                attempt: 0,
                state: State::Running,
                parent,
                writes: role.allowed_tools.iter().any(|tool| tool == "write"),
            },
            cwd: cwd.to_path_buf(),
            _lock: lock(&path)?,
            path,
        };
        if lease.path.exists() {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        lease.save(&lease.record)?;
        Ok(Some(lease))
    }

    pub fn acquire(cwd: &Path, session: &str, choice_id: &str) -> io::Result<Self> {
        Self::acquire_inner(cwd, session, choice_id, true)
    }

    fn acquire_inner(
        cwd: &Path,
        session: &str,
        choice_id: &str,
        check_parent: bool,
    ) -> io::Result<Self> {
        let (sub_id, _) = choice_id
            .strip_prefix(CHOICE_PREFIX)
            .and_then(|id| id.rsplit_once('-'))
            .filter(|(id, _)| safe_id(id))
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let path = directory(cwd, session)?.join(format!("{sub_id}.json"));
        read_record(&path, session, sub_id)?;
        let guard = lock(&path)?;
        let record = read_record(&path, session, sub_id)?;
        if matches!(record.state, State::Closed) || record.choice_id() != choice_id {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        if check_parent && record.result().is_some() {
            if let Some(parent) = &record.parent {
                if parent_is_live(cwd, session) {
                    return Err(io::Error::from(io::ErrorKind::WouldBlock));
                }
                if parent_checkpoint(cwd, session, parent).is_none() {
                    return Err(io::Error::from(io::ErrorKind::NotFound));
                }
            }
        }
        Ok(Self {
            cwd: cwd.to_path_buf(),
            path,
            _lock: guard,
            record,
        })
    }

    fn save(&self, record: &DelegateRecovery) -> io::Result<()> {
        save_json(&self.path, record)
    }

    fn update(&mut self, state: State, next_attempt: bool) -> io::Result<()> {
        let mut record = self.record.clone();
        record.state = state;
        if next_attempt {
            record.attempt += 1;
        }
        self.save(&record)?;
        self.record = record;
        Ok(())
    }

    pub(crate) fn start(&mut self) -> io::Result<()> {
        let state = match &self.record.state {
            State::Result(_) => self.record.state.clone(),
            _ => State::Running,
        };
        self.update(state, true)
    }

    pub(crate) fn finish_child(&mut self, response: &str) -> io::Result<()> {
        if self.record.parent.is_some() && self.running() {
            self.update(State::Result(response.into()), false)?;
            let _ =
                std::fs::remove_dir_all(step_journal::inflight_dir(&self.cwd, &self.record.root()));
            return Ok(());
        }
        self.close()
    }

    pub(crate) fn waiting(&mut self, reason: String) -> io::Result<Option<ChatEvent>> {
        if matches!(self.record.state, State::Closed) {
            return Ok(None);
        }
        self.update(State::Waiting(reason), false)?;
        Ok(Some(self.record.event(&self.cwd)))
    }

    pub(crate) fn running(&self) -> bool {
        matches!(self.record.state, State::Running)
    }

    pub fn close(&mut self) -> io::Result<()> {
        if !matches!(self.record.state, State::Closed) {
            self.update(State::Closed, false)?;
        }
        let _ = std::fs::remove_dir_all(step_journal::inflight_dir(&self.cwd, &self.record.root()));
        Ok(())
    }
}

fn records<'a>(
    cwd: &Path,
    session: &'a str,
) -> impl Iterator<Item = (PathBuf, DelegateRecovery)> + 'a {
    directory(cwd, session)
        .and_then(std::fs::read_dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(move |entry| {
            let path = entry.path();
            let sub_id = path.file_stem()?.to_str()?;
            if path.extension()?.to_str()? != "json" || !safe_id(sub_id) {
                return None;
            }
            let record = read_record(&path, session, sub_id).ok()?;
            (!matches!(record.state, State::Closed)).then_some((path, record))
        })
}

pub(crate) fn has_unresolved(cwd: &Path, session: &str, role: &str, task: &str) -> bool {
    records(cwd, session).any(|(_, record)| {
        record.result().is_none() && record.role_id == role && record.task == task
    })
}

pub(crate) fn retire_parent_result(cwd: &Path, session: &str, turn: &str) {
    for (_, record) in records(cwd, session) {
        if record.result().is_some()
            && record
                .parent
                .as_ref()
                .is_some_and(|parent| parent.turn == turn)
        {
            if let Ok(mut lease) = Lease::acquire_inner(cwd, session, &record.choice_id(), false) {
                let _ = lease.close();
            }
        }
    }
    clear_parent_call(cwd, session, turn);
}

pub fn pending(cwd: &Path, session: &str) -> Vec<DelegateRecovery> {
    let mut pending = records(cwd, session)
        .filter_map(|(path, original)| {
            let _lock = lock(&path).ok()?;
            let record = read_record(&path, session, &original.sub_id).ok()?;
            if record.result().is_some()
                && !record.parent.as_ref().is_some_and(|parent| {
                    parent_checkpoint(cwd, session, parent).is_some()
                        && !parent_is_live(cwd, session)
                })
            {
                return None;
            }
            (!matches!(record.state, State::Closed)).then_some(record)
        })
        .collect::<Vec<_>>();
    pending.sort_by(|a, b| a.sub_id.cmp(&b.sub_id));
    pending
}

pub fn remove_session(cwd: &Path, session: &str) {
    if let Ok(dir) = directory(cwd, session) {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(sub_id) = path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .filter(|id| safe_id(id))
                {
                    let root = format!("delegate-{sub_id}");
                    let _ = std::fs::remove_dir_all(step_journal::inflight_dir(cwd, &root));
                }
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}

pub(crate) type SharedLease = std::sync::Arc<parking_lot::Mutex<Lease>>;

impl Lease {
    pub(crate) fn is_in(&self, cwd: &Path) -> bool {
        self.cwd == cwd
    }
}

pub(crate) fn publish_waiting(
    lease: &SharedLease,
    events: &tokio::sync::broadcast::Sender<ChatEvent>,
    reason: String,
) -> bool {
    match lease.lock().waiting(reason) {
        Ok(Some(event)) => {
            let _ = events.send(event);
            true
        }
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(%error, "could not save delegate decision");
            false
        }
    }
}

pub(crate) struct CancelOnDrop {
    pub lease: Option<SharedLease>,
    pub sub_cancel: tokio_util::sync::CancellationToken,
    pub session_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub turn_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        let cancelled = self.sub_cancel.is_cancelled()
            || self.session_cancel.load(Ordering::SeqCst)
            || self.turn_cancel.load(Ordering::SeqCst);
        if cancelled {
            if let Some(lease) = &self.lease {
                if let Err(error) = lease.lock().close() {
                    tracing::warn!(%error, "could not close cancelled delegate");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model_resolver::ModelTier, role::RoleCategory};
    use latte_ai::models::ToolCall;
    use serde_json::json;

    fn writer() -> Role {
        Role {
            id: "writer".into(),
            name: "writer".into(),
            category: RoleCategory::Execution,
            system_prompt: "write the requested artifact".into(),
            default_model_tier: ModelTier::Standard,
            model_chain: Vec::new(),
            default_params: Default::default(),
            allowed_tools: vec!["write".into()],
            icon: String::new(),
        }
    }

    #[test]
    fn delegate_write_requires_a_success_receipt_and_restores_the_original_call() {
        let cwd = tempfile::tempdir().unwrap();
        let lease = Lease::create(
            cwd.path(),
            "ui-test",
            "writer-1",
            &writer(),
            "write the artifact",
            None,
        )
        .unwrap()
        .unwrap();
        let journal = lease.record.journal(cwd.path());
        let args = json!({"path": "document.md", "content": "approved text"});
        let call = ToolCall {
            id: "native-write".into(),
            name: "write".into(),
            arguments: args.clone(),
            arguments_raw: None,
            arguments_parse_error: None,
        };
        journal
            .prepare_batch(
                            "live-write-batch",
                &[
                    Message::user(&journal.prompt),
                    Message::assistant_with_tool_calls("", vec![call]),
                ],
                0,
                &[],
            )
            .unwrap();
        let operation =
            crate::tool_effects::Operation::begin(&journal, "write", "native-write", &args)
                .unwrap();
        let target = cwd.path().join("document.md");
        std::fs::write(&target, "approved text").unwrap();
        assert!(lease.record.verify_tools_for_resume(cwd.path()).is_err());
        let ChatEvent::ChoiceRequested { options, .. } = lease.record.event(cwd.path()) else {
            panic!("expected choice")
        };
        assert!(!options.iter().any(|option| option.label == "从断点继续"));

        operation
            .finish(
                cwd.path(),
                &args,
                &Ok(json!({"path":"document.md", "success":true})),
            )
            .unwrap();
        lease.record.verify_tools_for_resume(cwd.path()).unwrap();
        let saved = lease.record.saved(cwd.path()).unwrap();
        assert_eq!(
            saved.messages.last().unwrap().tool_call_id.as_deref(),
            Some("native-write")
        );
        assert_eq!(saved.tool_count, 1);
        std::fs::write(target, "newer user edit").unwrap();
        assert!(lease.record.verify_tools_for_resume(cwd.path()).is_err());
    }
}
