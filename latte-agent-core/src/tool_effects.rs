//! Durable observations for workflow tools that may change external state.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use latte_ai::models::{Message, Role};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::step_journal::StepJournalCfg;

#[cfg(unix)]
#[path = "write_commit.rs"]
mod write_commit;
#[cfg(unix)]
pub(crate) use write_commit::wrap as wrap_builtin_write;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Started,
    Acknowledged,
    Rejected,
    Unknown,
    Reconciled,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    id: String,
    step: String,
    call_id: String,
    tool: String,
    outcome: Outcome,
    expected: Option<String>,
    #[serde(default)]
    requested_path: Option<PathBuf>,
    /// Acknowledged physical target relative to the workspace root.
    written_path: Option<PathBuf>,
    staged: bool,
    checkpointed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    write_reply: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    write_intent: Option<WriteIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<CommandObservation>,
}

#[derive(Serialize, Deserialize)]
struct WriteIntent {
    target: PathBuf,
    reply: Value,
}

#[derive(Serialize, Deserialize)]
struct CommandObservation {
    fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before: Option<crate::command_observation::Snapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    on_timeout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed_at: Option<u64>,
}

pub(crate) fn is_command(tool: &str) -> bool {
    matches!(tool, "bash" | "spawn")
}

fn command_fingerprint(tool: &str, input: &Value) -> Option<String> {
    if !is_command(tool)
        || input["command"].as_str().is_none_or(str::is_empty)
        || ["async", "wait", "kill"]
            .iter()
            .any(|key| input[*key] == true)
    {
        return None;
    }
    let bytes = serde_json::to_vec(&(
        tool,
        &input["command"],
        &input["args"],
        &input["env"],
        &input["stdin"],
    ))
    .ok()?;
    Some(hex(ring::digest::digest(&ring::digest::SHA256, &bytes)))
}

pub(crate) fn tracked(tool: &str) -> bool {
    matches!(
        tool,
        "write" | "edit" | "delete" | "ast_edit" | "bash" | "spawn" | "shell" | "python"
    )
}

/// An interrupted query can be represented as a missing result in the native
/// batch. Keep this to the exact builtin names supported by write recovery.
pub(crate) fn write_batch_read(tool: &str) -> bool {
    matches!(tool, "read" | "find" | "grep")
}

pub(crate) struct Operation {
    record: Receipt,
    path: PathBuf,
}

impl Operation {
    pub(crate) fn begin(
        journal: &StepJournalCfg,
        tool: &str,
        call_id: &str,
        input: &Value,
    ) -> io::Result<Self> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let record = Receipt {
            id: id.clone(),
            step: journal.key.clone(),
            call_id: call_id.to_string(),
            tool: tool.to_string(),
            outcome: Outcome::Started,
            expected: input
                .get("content")
                .and_then(Value::as_str)
                .filter(|_| tool == "write")
                .map(|text| hex(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()))),
            requested_path: input
                .get("path")
                .and_then(Value::as_str)
                .and_then(|path| requested_relative(&journal.cwd, Path::new(path))),
            written_path: None,
            staged: false,
            checkpointed: false,
            write_reply: None,
            write_intent: None,
            command: command_fingerprint(tool, input).map(|fingerprint| CommandObservation {
                fingerprint,
                before: Some(crate::command_observation::Snapshot::capture(&journal.cwd)),
                on_timeout: None,
                confirmed_at: None,
            }),
        };
        let path = crate::step_journal::inflight_dir(&journal.cwd, &journal.root)
            .join(format!("live-effect.{id}.json"));
        store(&path, &record)?;
        Ok(Self { record, path })
    }

    pub(crate) async fn execute<F: std::future::Future>(
        &self,
        cwd: &Path,
        future: F,
    ) -> F::Output {
        #[cfg(unix)]
        if self.record.is_write() && !self.record.call_id.is_empty() {
            return write_commit::RECEIPT
                .scope((cwd.to_owned(), self.path.clone()), future)
                .await;
        }
        let _ = cwd;
        future.await
    }

    pub(crate) fn finish(
        mut self,
        cwd: &Path,
        input: &Value,
        result: &Result<Value, latte_rs_agent_tools::error::ToolError>,
    ) -> io::Result<()> {
        use latte_rs_agent_tools::error::ToolError;
        self.record.outcome = match result {
            Ok(value) if value["status"] == "running" || value["success"] == false => {
                Outcome::Unknown
            }
            Ok(value) => {
                if self.record.is_write()
                    && value["success"] == true
                    && value["path"].as_str() == input["path"].as_str()
                {
                    let staged = value["stagedAs"].as_str();
                    if let Some(target) = staged.or_else(|| value["path"].as_str()) {
                        self.record.written_path = workspace_relative(cwd, Path::new(target));
                        self.record.staged = staged.is_some();
                    }
                    if !self.record.staged
                        && self.record.written_path.is_some()
                        && serde_json::to_vec(value)?.len() <= 8192
                    {
                        self.record.write_reply = Some(value.clone());
                    }
                }
                Outcome::Acknowledged
            }
            Err(ToolError::Validation { .. } | ToolError::ToolNotFound { .. }) => Outcome::Rejected,
            Err(_) => Outcome::Unknown,
        };
        if let Some(command) = &mut self.record.command {
            let before = command.before.take();
            if matches!(result, Err(ToolError::ToolTimeout { .. })) {
                command.on_timeout = before.map(|before| {
                    before.describe_changes(&crate::command_observation::Snapshot::capture(cwd))
                });
            }
        }
        #[cfg(unix)]
        if self.record.is_write() {
            // Publication may have reached disk before an error in the
            // executor or an outer hook. Keep its proof until recovery.
            if self.record.write_reply.is_none() {
                self.record.write_intent = read_receipt(&self.path)?.write_intent;
            }
        }
        store(&self.path, &self.record)?;
        #[cfg(unix)]
        if self.record.write_reply.is_some() {
            write_commit::remove_witness(&self.path);
        }
        Ok(())
    }
}

impl Receipt {
    fn is_write(&self) -> bool {
        self.tool == "write"
    }

    fn has_reply_in(&self, snapshot: &crate::step_journal::SavedStep) -> bool {
        !self.call_id.is_empty()
            && snapshot.messages.iter().any(|message| {
                message.role == Role::Tool
                    && message.tool_call_id.as_deref() == Some(self.call_id.as_str())
            })
    }

    fn matches_write_call(&self, cwd: &Path, call: &latte_ai::models::ToolCall) -> bool {
        self.is_write()
            && call.name == "write"
            && !call.id.is_empty()
            && self.call_id == call.id
            && call.arguments["path"]
                .as_str()
                .and_then(|path| requested_relative(cwd, Path::new(path)))
                == self.requested_path
            && call.arguments["content"]
                .as_str()
                .map(|content| {
                    hex(ring::digest::digest(
                        &ring::digest::SHA256,
                        content.as_bytes(),
                    ))
                })
                .as_ref()
                == self.expected.as_ref()
    }

    fn has_native_write_reply(
        &self,
        cwd: &Path,
        snapshot: &crate::step_journal::SavedStep,
    ) -> bool {
        self.has_reply_in(snapshot)
            && snapshot
                .messages
                .iter()
                .filter_map(|message| message.tool_calls.as_ref())
                .flatten()
                .any(|call| self.matches_write_call(cwd, call))
    }
}

fn store(path: &Path, record: &Receipt) -> io::Result<()> {
    let dir = path.parent().expect("effect receipt parent");
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, record)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn requested_relative(cwd: &Path, path: &Path) -> Option<PathBuf> {
    let relative = if path.is_absolute() {
        path.strip_prefix(cwd).ok()?
    } else {
        path
    };
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(relative.to_path_buf())
}

fn workspace_relative(cwd: &Path, path: &Path) -> Option<PathBuf> {
    let root = cwd.canonicalize().ok()?;
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        root.join(path)
    };
    absolute
        .canonicalize()
        .ok()?
        .strip_prefix(root)
        .ok()
        .map(Path::to_owned)
}

fn hex(digest: ring::digest::Digest) -> String {
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

const MAX_VERIFIABLE_WRITE: usize = 16 * 1024 * 1024;

fn file_hash(cwd: &Path, relative: &Path) -> Option<String> {
    let root = cwd.canonicalize().ok()?;
    let target = root.join(relative).canonicalize().ok()?;
    if !target.starts_with(&root) || !target.metadata().ok()?.is_file() {
        return None;
    }
    hash_open_file(std::fs::File::open(target).ok()?)
}

fn hash_open_file(file: std::fs::File) -> Option<String> {
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut file = file.take(MAX_VERIFIABLE_WRITE as u64 + 1);
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0; 8192];
    loop {
        let count = file.read(&mut buffer).ok()?;
        if count == 0 {
            return (file.limit() > 0).then(|| hex(digest.finish()));
        }
        digest.update(&buffer[..count]);
    }
}

fn read_receipt(path: &Path) -> io::Result<Receipt> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

fn records(cwd: &Path, root: &str) -> io::Result<Vec<(PathBuf, Receipt)>> {
    let dir = crate::step_journal::inflight_dir(cwd, root);
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut records = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with("live-effect.") || name.starts_with("carry-effect."))
            && name.ends_with(".json")
        {
            records.push((entry.path(), read_receipt(&entry.path())?));
        }
    }
    Ok(records)
}

fn recoverable_records(cwd: &Path, root: &str) -> io::Result<Vec<(PathBuf, Receipt)>> {
    let records = records(cwd, root)?;
    #[cfg(unix)]
    let records = records
        .into_iter()
        .map(|(path, mut receipt)| {
            write_commit::recover(cwd, &path, &mut receipt);
            (path, receipt)
        })
        .collect();
    Ok(records)
}

pub(crate) fn checkpoint(
    journal: &StepJournalCfg,
    messages: &[latte_ai::models::Message],
) -> io::Result<()> {
    let mut synced = false;
    for (path, mut receipt) in records(&journal.cwd, &journal.root)? {
        if receipt.step == journal.key
            && !receipt.call_id.is_empty()
            && receipt.outcome == Outcome::Acknowledged
            && !receipt.checkpointed
            && messages
                .iter()
                .any(|message| message.tool_call_id.as_deref() == Some(&receipt.call_id))
        {
            if !synced {
                crate::step_journal::sync_live_step(&journal.cwd, &journal.root, &journal.key)?;
                synced = true;
            }
            receipt.checkpointed = true;
            store(&path, &receipt)?;
        }
    }
    Ok(())
}

pub(crate) fn has_uncertain_operations(cwd: &Path, root: &str) -> io::Result<bool> {
    Ok(recoverable_records(cwd, root)?
        .iter()
        .any(|(_, receipt)| matches!(receipt.outcome, Outcome::Started | Outcome::Unknown)))
}

fn command_record(
    cwd: &Path,
    root: &str,
) -> io::Result<Option<(PathBuf, Receipt, crate::step_journal::SavedStep)>> {
    let mut effects = records(cwd, root)?
        .into_iter()
        .filter(|(_, receipt)| receipt.outcome != Outcome::Rejected);
    let Some((path, receipt)) = effects.next() else {
        return Ok(None);
    };
    if effects.next().is_some()
        || !matches!(receipt.outcome, Outcome::Unknown | Outcome::Reconciled)
    {
        return Ok(None);
    }
    let Some(command) = receipt
        .command
        .as_ref()
        .filter(|command| command.on_timeout.is_some())
    else {
        return Ok(None);
    };
    let Some(batch) = crate::step_journal::pending_command_batch(cwd, root, &receipt.step) else {
        return Ok(None);
    };
    let Some(assistant) = batch
        .messages
        .last()
        .filter(|message| message.role == Role::Assistant)
    else {
        return Ok(None);
    };
    let Some([call]) = assistant.tool_calls.as_deref() else {
        return Ok(None);
    };
    if call.id != receipt.call_id
        || receipt.call_id.is_empty()
        || call.name != receipt.tool
        || command_fingerprint(&call.name, &call.arguments).as_ref() != Some(&command.fingerprint)
    {
        return Ok(None);
    }
    Ok(Some((path, receipt, batch)))
}

pub(crate) fn command_review_step(cwd: &Path, root: &str) -> io::Result<Option<String>> {
    Ok(command_record(cwd, root)?.map(|(_, receipt, _)| receipt.step))
}

pub(crate) fn reconcile_command(cwd: &Path, root: &str, step: &str) -> io::Result<()> {
    let (path, mut receipt, mut batch) = command_record(cwd, root)?
        .filter(|(_, receipt, _)| receipt.step == step)
        .ok_or_else(|| io::Error::other("找不到可核实的命令超时回执和原工具调用"))?;
    let command = receipt.command.as_mut().expect("verified command receipt");
    if command.confirmed_at.is_none() {
        command.confirmed_at = Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        );
    }
    let observation = command
        .on_timeout
        .as_deref()
        .expect("verified timeout observation");
    batch.messages.push(Message::tool_result(&receipt.call_id, format!(
        "命令超时。用户已人工核实并处置影响。执行结果仍未确认为成功。只能报告已知情况，不重跑命令。{observation}"
    )));
    batch
        .tool_summaries
        .push(format!("{} → ✗ 命令超时，用户已人工处置", receipt.tool));
    crate::step_journal::write_step(cwd, root, step, &batch)?;
    receipt.outcome = Outcome::Reconciled;
    store(&path, &receipt)
}

pub(crate) fn reconciled_command_step(cwd: &Path, root: &str) -> io::Result<Option<String>> {
    let Some((_, receipt, _)) = command_record(cwd, root)? else {
        return Ok(None);
    };
    if receipt.outcome != Outcome::Reconciled {
        return Ok(None);
    }
    let confirmed = receipt
        .command
        .as_ref()
        .is_some_and(|command| command.confirmed_at.is_some());
    if !confirmed
        || !crate::step_journal::saved_step(cwd, root, &receipt.step)
            .is_some_and(|snapshot| receipt.has_reply_in(&snapshot))
    {
        return Err(io::Error::other("命令的人工处置结果未进入检查点"));
    }
    Ok(Some(receipt.step))
}

pub(crate) fn resume_block(cwd: &Path, root: &str) -> io::Result<bool> {
    Ok(records(cwd, root)?
        .into_iter()
        .any(|(_, receipt)| match receipt.outcome {
            Outcome::Started | Outcome::Unknown => true,
            // A stop between the two atomic renames can leave the receipt flag
            // stale even though the tool result is in the saved conversation.
            Outcome::Acknowledged => {
                !receipt.checkpointed
                    && !crate::step_journal::saved_step(cwd, root, &receipt.step)
                        .is_some_and(|saved| receipt.has_native_write_reply(cwd, &saved))
            }
            Outcome::Rejected => false,
            Outcome::Reconciled => !reconciled_command_step(cwd, root)
                .is_ok_and(|step| step.as_ref() == Some(&receipt.step)),
        }))
}

pub(crate) fn has_acknowledged_write(cwd: &Path, root: &str, step: &str) -> bool {
    recoverable_records(cwd, root).map_or(true, |records| {
        records.iter().any(|(_, receipt)| {
            receipt.step == step && receipt.is_write() && receipt.outcome == Outcome::Acknowledged
        })
    })
}

pub(crate) fn acknowledged_write_steps(cwd: &Path, root: &str) -> io::Result<Vec<String>> {
    Ok(recoverable_records(cwd, root)?
        .into_iter()
        .filter_map(|(_, receipt)| {
            (receipt.is_write() && receipt.outcome == Outcome::Acknowledged).then_some(receipt.step)
        })
        .collect())
}

pub(crate) fn checkpointed_staged_digests(
    cwd: &Path,
    root: &str,
) -> io::Result<std::collections::HashSet<(PathBuf, String)>> {
    Ok(records(cwd, root)?.into_iter().filter_map(|(_, receipt)| {
        if receipt.is_write() && receipt.staged && receipt.checkpointed
            && receipt.outcome == Outcome::Acknowledged
        {
            receipt.requested_path.zip(receipt.expected)
        } else {
            None
        }
    }).collect())
}

/// Verify files first. If the batch snapshot is missing its replies, repair it
/// using the original call IDs and the exact acknowledgements. Never run tools here.
pub(crate) fn verify_writes_for_resume(cwd: &Path, root: &str, step: &str) -> io::Result<usize> {
    verify_write_branch(cwd, root, step, &std::collections::HashSet::new())
}

pub(crate) fn verify_parallel_writes_for_resume(
    cwd: &Path,
    root: &str,
    branches: &std::collections::HashSet<String>,
) -> io::Result<()> {
    for branch in branches {
        verify_write_branch(cwd, root, branch, branches)?;
    }
    Ok(())
}

fn verify_write_branch(
    cwd: &Path,
    root: &str,
    step: &str,
    pending_branches: &std::collections::HashSet<String>,
) -> io::Result<usize> {
    use crate::step_journal;
    let conflict = |message| io::Error::other(message);
    let records = recoverable_records(cwd, root)?;
    let saved = step_journal::saved_step(cwd, root, step);
    let mut verified = Vec::new();
    let mut missing = Vec::new();
    for (_, receipt) in &records {
        if matches!(receipt.outcome, Outcome::Started | Outcome::Unknown) {
            return Err(conflict("存在结果不明的操作"));
        }
        if receipt.outcome == Outcome::Rejected {
            continue;
        }
        if receipt.step != step {
            if !pending_branches.contains(&receipt.step)
                && !receipt.checkpointed
                && !step_journal::saved_step(cwd, root, &receipt.step)
                    .is_some_and(|snapshot| receipt.has_reply_in(&snapshot))
            {
                return Err(conflict("其他步骤存在尚未进入检查点的操作"));
            }
            continue;
        }
        let written = receipt
            .written_path
            .as_deref()
            .zip(receipt.expected.as_ref());
        let Some((path, expected)) = written.filter(|_| receipt.is_write() && !receipt.staged)
        else {
            return Err(conflict("此步骤包含暂存或尚未支持核实的操作"));
        };
        if receipt
            .requested_path
            .as_deref()
            .is_some_and(|requested| workspace_relative(cwd, requested).as_deref() != Some(path))
            || file_hash(cwd, path).as_ref() != Some(expected)
        {
            return Err(conflict("工作区文件缺失或内容已变化，无法核实原写入"));
        }
        if verified
            .iter()
            .any(|prior: &&Receipt| prior.call_id == receipt.call_id)
        {
            return Err(conflict("同一步骤的写入回执重复使用调用 ID"));
        }
        verified.push(receipt);
        #[cfg(unix)]
        if receipt.write_intent.is_some() {
            write_commit::sync_target(cwd, path)?;
        }
        let already_saved = saved
            .as_ref()
            .is_some_and(|snapshot| receipt.has_native_write_reply(cwd, snapshot));
        if !already_saved {
            missing.push(receipt);
        } else if receipt.write_intent.is_some()
            && !saved.as_ref().is_some_and(|snapshot| {
                snapshot.messages.iter().any(|message| {
                    message.role == Role::Tool
                        && message.tool_call_id.as_deref() == Some(receipt.call_id.as_str())
                        && serde_json::from_str::<Value>(&message.as_text()).ok().as_ref()
                            == receipt.write_reply.as_ref()
                })
            })
        {
            return Err(conflict("保存的工具结果与文件发布凭据不一致"));
        }
    }
    if verified.is_empty() {
        return Err(conflict("此步骤没有可核实的本地写入"));
    }
    if !missing.is_empty() {
        let mut batch = step_journal::pending_write_batch(cwd, root, step)
            .ok_or_else(|| conflict("找不到保存的写入调用批次"))?;
        let calls = batch
            .messages
            .last()
            .filter(|message| message.role == Role::Assistant)
            .and_then(|message| message.tool_calls.clone())
            .ok_or_else(|| conflict("没有可恢复的写入调用"))?;
        if calls.iter().filter(|call| call.name == "write").count() != missing.len() {
            return Err(conflict("写入调用批次尚未完整返回"));
        }
        let mut restored = std::collections::HashSet::new();
        for call in &calls {
            if call.id.is_empty() || !restored.insert(&call.id) {
                return Err(conflict("恢复批次的调用 ID 重复或为空"));
            }
            if write_batch_read(&call.name) {
                let reply = serde_json::json!({
                    "success": false,
                    "error": "恢复时没有保存这次只读调用的结果。如仍需要，可重新调用此只读工具。",
                });
                batch.messages.push(Message::tool_result(
                    &call.id,
                    serde_json::to_string(&reply)?,
                ));
                batch.tool_summaries.push(format!("{} → ✗ 结果未保存", call.name));
                continue;
            }
            if call.name != "write" {
                return Err(conflict("恢复批次包含尚未支持的工具"));
            }
            let receipt = missing
                .iter()
                .copied()
                .find(|receipt| receipt.matches_write_call(cwd, call))
                .ok_or_else(|| conflict("写入回执与原工具调用不匹配"))?;
            let reply = receipt
                .write_reply
                .as_ref()
                .ok_or_else(|| conflict("回执没有保存对应的写入结果"))?;
            batch.messages.push(Message::tool_result(
                &call.id,
                serde_json::to_string_pretty(reply)?,
            ));
            batch
                .tool_summaries
                .push(format!("{} → 已核实本地写入", call.name));
            batch.tool_count += 1;
        }
        if !verified
            .iter()
            .all(|receipt| receipt.has_native_write_reply(cwd, &batch))
        {
            return Err(conflict("恢复后的批次缺少先前的写入结果"));
        }
        step_journal::write_step(cwd, root, step, &batch)?;
    }
    if verified.iter().any(|receipt| !receipt.checkpointed) {
        step_journal::sync_saved_step(cwd, root, step)?;
    }
    let count = verified.len();
    for (path, mut receipt) in records {
        if receipt.step == step && receipt.outcome == Outcome::Acknowledged && !receipt.checkpointed
        {
            receipt.checkpointed = true;
            receipt.write_intent = None;
            store(&path, &receipt)?;
            #[cfg(unix)]
            write_commit::remove_witness(&path);
        }
    }
    Ok(count)
}

pub(crate) fn timeout_summary(cwd: &Path, root: &str) -> String {
    let records = match recoverable_records(cwd, root) {
        Ok(records) if records.is_empty() => return String::new(),
        Ok(records) => records,
        Err(_) => return "无法读取工具执行回执，需核实。".into(),
    };
    let mut confirmed = 0;
    let mut staged = 0;
    let mut unresolved = 0;
    let mut uncheckpointed = 0;
    let mut missing_write_replies = 0;
    let mut ids = Vec::new();
    let mut verified_paths = Vec::new();
    let mut file_checks = 0;
    let mut command_observations = Vec::new();
    for (_, receipt) in records {
        if command_observations.len() < 3 {
            if let Some(command) = &receipt.command {
                if let Some(observation) = &command.on_timeout {
                    command_observations
                        .push(format!("{} {}：{observation}", receipt.tool, receipt.id));
                } else if receipt.outcome == Outcome::Started {
                    if let Some(before) = &command.before {
                        let after = crate::command_observation::Snapshot::capture(cwd);
                        command_observations.push(format!(
                            "{} {} 尚无终止回执。{}",
                            receipt.tool,
                            receipt.id,
                            before.describe_changes(&after)
                        ));
                    }
                }
            }
        }
        if matches!(receipt.outcome, Outcome::Started | Outcome::Unknown) {
            unresolved += 1;
            if ids.len() < 5 {
                let path = receipt
                    .requested_path
                    .as_ref()
                    .map(|path| format!("（{}）", path.display()))
                    .unwrap_or_default();
                ids.push(format!("{} {}{path}", receipt.tool, receipt.id));
            }
        }
        if receipt.outcome == Outcome::Acknowledged {
            if receipt.write_intent.is_some() {
                missing_write_replies += 1;
            } else {
                uncheckpointed += usize::from(!receipt.checkpointed);
            }
            if let Some((path, expected)) = receipt
                .written_path
                .as_deref()
                .zip(receipt.expected.as_ref())
            {
                if file_checks >= 8 {
                    continue;
                }
                file_checks += 1;
                if file_hash(cwd, path).as_ref() == Some(expected) {
                    if receipt.staged {
                        staged += 1;
                    } else {
                        confirmed += 1;
                        if verified_paths.len() < 5 {
                            verified_paths.push(format!("{}（{}）", path.display(), receipt.id));
                        }
                    }
                }
            }
        }
    }
    let affected = if ids.is_empty() {
        String::new()
    } else {
        format!(" 待核实操作：{}。", ids.join("、"))
    };
    let verified = if verified_paths.is_empty() {
        String::new()
    } else {
        format!(" 已确认文件：{}。", verified_paths.join("、"))
    };
    let observations = if command_observations.is_empty() {
        String::new()
    } else {
        format!(" {}", command_observations.join(" "))
    };
    let missing_replies = if missing_write_replies == 0 {
        String::new()
    } else {
        format!(" {missing_write_replies} 次写入已发布，成功回执待恢复。")
    };
    format!("工具回执（抽查至多 8 个文件版本）：{confirmed} 次写入的文件内容已核实，{staged} 次仅核实暂存内容，{uncheckpointed} 次已返回但尚未进入检查点，{unresolved} 次结果不明。{missing_replies}{affected}{verified}{observations}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use latte_ai::models::{Message, Role};
    use serde_json::json;

    fn journal(dir: &Path) -> StepJournalCfg {
        StepJournalCfg {
            cwd: dir.to_owned(),
            root: "wf-receipts".into(),
            key: "writer:write".into(),
            prompt: "write an artifact".into(),
        }
    }

    #[test]
    fn interrupted_command_reports_observed_changes_without_unlocking_resume() {
        let cwd = tempfile::tempdir().unwrap();
        let journal = journal(cwd.path());
        let args = json!({"command": "perform external work"});
        let call = latte_ai::models::ToolCall {
            id: "in-flight".into(),
            name: "bash".into(),
            arguments: args.clone(),
            arguments_raw: None,
            arguments_parse_error: None,
        };
        journal
            .prepare_batch(
                "live-command-batch",
                &[
                    Message::user("run"),
                    Message::assistant_with_tool_calls("", vec![call]),
                ],
                0,
                &[],
            )
            .unwrap();
        let operation = Operation::begin(&journal, "bash", "in-flight", &args).unwrap();
        std::fs::write(cwd.path().join("partial.txt"), "already changed").unwrap();
        drop(operation);
        let summary = timeout_summary(cwd.path(), &journal.root);
        assert!(
            summary.contains("新增 partial.txt") && summary.contains("尚无终止回执"),
            "{summary}"
        );
        assert_eq!(
            command_review_step(cwd.path(), &journal.root).unwrap(),
            None
        );
        assert!(reconcile_command(cwd.path(), &journal.root, &journal.key).is_err());
        assert!(resume_block(cwd.path(), &journal.root).unwrap());
    }

    #[test]
    fn matching_bytes_without_a_completion_receipt_remain_unresolved() {
        let dir = tempfile::tempdir().unwrap();
        let journal = journal(dir.path());
        let file = dir.path().join("output.md");
        let args = json!({"path": file, "content": "sensitive draft"});
        let operation = Operation::begin(&journal, "write", "call-1", &args).unwrap();
        let raw = std::fs::read_to_string(&operation.path).unwrap();
        assert!(!raw.contains("sensitive draft"));
        std::fs::write(&file, "sensitive draft").unwrap();
        // Losing the runner here is indistinguishable from an in-flight write.
        drop(operation);
        assert!(resume_block(dir.path(), &journal.root).unwrap());
        assert!(timeout_summary(dir.path(), &journal.root).contains("1 次结果不明"));
    }

    #[test]
    fn acknowledged_write_is_verified_and_only_cleared_after_the_tool_reply_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let journal = journal(dir.path());
        let file = dir.path().join("output.md");
        let args = json!({"path": file, "content": "accepted text"});
        let operation = Operation::begin(&journal, "write", "call-1", &args).unwrap();
        std::fs::write(&file, "accepted text").unwrap();
        operation
            .finish(
                dir.path(),
                &args,
                &Ok(json!({"path": file, "success": true})),
            )
            .unwrap();
        assert!(resume_block(dir.path(), &journal.root).unwrap());
        assert!(timeout_summary(dir.path(), &journal.root).contains("1 次写入的文件内容已核实"));
        let msg = Message {
            role: Role::Tool,
            content: vec![],
            tool_call_id: Some("call-1".into()),
            tool_calls: None,
        };
        journal.save(&[msg], 1, &[]);
        assert!(!resume_block(dir.path(), &journal.root).unwrap());
        std::fs::write(&file, "modified later").unwrap();
        assert!(timeout_summary(dir.path(), &journal.root).contains("0 次写入的文件内容已核实"));
    }

    #[test]
    fn only_a_complete_acknowledged_write_batch_can_rebuild_the_snapshot() {
        use latte_ai::models::ToolCall;

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let journal = journal(cwd);
        let calls = ["first", "second"].map(|id| ToolCall {
            id: id.into(),
            name: "write".into(),
            arguments: json!({"path": format!("{id}.md"), "content": id}),
            arguments_raw: None,
            arguments_parse_error: None,
        });
        let messages = [
            Message::user(&journal.prompt),
            Message::assistant_with_tool_calls("", calls.to_vec()),
        ];
        journal
            .prepare_batch("live-write-batch", &messages, 0, &[])
            .unwrap();

        for call in &calls {
            let path = call.arguments["path"].as_str().unwrap();
            let operation = Operation::begin(&journal, "write", &call.id, &call.arguments).unwrap();
            std::fs::write(cwd.join(path), &call.id).unwrap();
            if call.id == "second" {
                assert!(verify_writes_for_resume(cwd, &journal.root, &journal.key).is_err());
                assert!(
                    crate::step_journal::saved_step(cwd, &journal.root, &journal.key).is_none()
                );
            }
            operation
                .finish(
                    cwd,
                    &call.arguments,
                    &Ok(json!({"success": true, "path": path})),
                )
                .unwrap();
        }
        assert!(resume_block(cwd, &journal.root).unwrap());
        assert_eq!(
            verify_writes_for_resume(cwd, &journal.root, &journal.key).unwrap(),
            2
        );
        let saved = crate::step_journal::saved_step(cwd, &journal.root, &journal.key).unwrap();
        assert_eq!(saved.tool_count, 2);
        assert_eq!(saved.messages[2].tool_call_id.as_deref(), Some("first"));
        assert_eq!(saved.messages[3].tool_call_id.as_deref(), Some("second"));
        assert!(!resume_block(cwd, &journal.root).unwrap());
        assert_eq!(
            verify_writes_for_resume(cwd, &journal.root, &journal.key).unwrap(),
            2
        );
        assert_eq!(
            crate::step_journal::saved_step(cwd, &journal.root, &journal.key)
                .unwrap()
                .messages
                .len(),
            4
        );
    }

    #[test]
    fn staged_write_does_not_claim_publication() {
        let dir = tempfile::tempdir().unwrap();
        let journal = journal(dir.path());
        let dest = dir.path().join("output.md");
        let draft = dir.path().join("draft.md");
        let args = json!({"path": dest, "content": "temporary content"});
        let operation = Operation::begin(&journal, "write", "call-1", &args).unwrap();
        std::fs::write(&draft, "temporary content").unwrap();
        operation
            .finish(
                dir.path(),
                &args,
                &Ok(json!({"path": dest, "stagedAs": draft, "success": true})),
            )
            .unwrap();
        assert!(timeout_summary(dir.path(), &journal.root).contains("1 次仅核实暂存内容"));
        assert!(!dest.exists());
    }
}
