//! Durable recovery for top-level delegates that have only used read-only tools.
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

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
}

pub struct Lease {
    pub record: DelegateRecovery,
    cwd: PathBuf,
    path: PathBuf,
    _lock: File,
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
            State::Closed => "",
        }
    }

    pub fn event(&self, cwd: &Path) -> ChatEvent {
        let checkpoint = if self.saved(cwd).is_some() {
            "已保存工具往返，可以从最近的断点继续。"
        } else {
            "尚无完整工具往返，继续时会从这条只读委派的起点执行。"
        };
        ChatEvent::ChoiceRequested {
            role_id: self.role_id.clone(),
            choice_id: self.choice_id(),
            question: format!(
                "委派 {} 等待处理。{}\n{}\n任务：{}",
                self.role_id,
                self.reason(),
                checkpoint,
                self.task
            ),
            multi: false,
            layout: "delegate-timeout".into(),
            allow_upload: false,
            wait: true,
            options: ["从断点继续", "中止", "让 Advisor 分析"]
                .into_iter()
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
    ) -> io::Result<Option<Self>> {
        if session.is_empty()
            || !role.allowed_tools.iter().all(|tool| {
                matches!(
                    tool.as_str(),
                    "read" | "list" | "search" | "find" | "grep" | "code_graph" | "code-graph"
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
        Ok(Self {
            cwd: cwd.to_path_buf(),
            path,
            _lock: guard,
            record,
        })
    }

    fn save(&self, record: &DelegateRecovery) -> io::Result<()> {
        let mut temp =
            tempfile::NamedTempFile::new_in(self.path.parent().expect("delegate directory"))?;
        temp.write_all(&serde_json::to_vec(record)?)?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path)?;
        Ok(())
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
        self.update(State::Running, true)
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
    records(cwd, session).any(|(_, record)| record.role_id == role && record.task == task)
}

pub fn pending(cwd: &Path, session: &str) -> Vec<DelegateRecovery> {
    let mut pending = records(cwd, session)
        .filter_map(|(path, original)| {
            let _lock = lock(&path).ok()?;
            let record = read_record(&path, session, &original.sub_id).ok()?;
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
