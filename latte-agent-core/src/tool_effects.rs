//! Durable observations for workflow tools that may change external state.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::step_journal::StepJournalCfg;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Started,
    Acknowledged,
    Rejected,
    Unknown,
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
}

pub(crate) fn tracked(tool: &str) -> bool {
    matches!(
        tool,
        "write" | "edit" | "delete" | "ast_edit" | "bash" | "shell" | "python"
    )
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
        };
        let path = crate::step_journal::inflight_dir(&journal.cwd, &journal.root)
            .join(format!("live-effect.{id}.json"));
        store(&path, &record)?;
        Ok(Self { record, path })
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
                if self.record.tool == "write"
                    && value["success"] == true
                    && value["path"].as_str() == input["path"].as_str()
                {
                    let staged = value["stagedAs"].as_str();
                    if let Some(target) = staged.or_else(|| value["path"].as_str()) {
                        self.record.written_path = workspace_relative(cwd, Path::new(target));
                        self.record.staged = staged.is_some();
                    }
                }
                Outcome::Acknowledged
            }
            Err(ToolError::Validation { .. } | ToolError::ToolNotFound { .. }) => Outcome::Rejected,
            Err(_) => Outcome::Unknown,
        };
        store(&self.path, &self.record)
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

fn file_hash(cwd: &Path, relative: &Path) -> Option<String> {
    let root = cwd.canonicalize().ok()?;
    let target = root.join(relative).canonicalize().ok()?;
    if !target.starts_with(&root) || !target.metadata().ok()?.is_file() {
        return None;
    }
    let bytes = 16 * 1024 * 1024;
    let mut file = std::fs::File::open(target).ok()?.take(bytes + 1);
    if !file.get_ref().metadata().ok()?.is_file() {
        return None;
    }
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
            records.push((
                entry.path(),
                serde_json::from_slice(&std::fs::read(entry.path())?)?,
            ));
        }
    }
    Ok(records)
}

pub(crate) fn checkpoint(
    journal: &StepJournalCfg,
    messages: &[latte_ai::models::Message],
) -> io::Result<()> {
    for (path, mut receipt) in records(&journal.cwd, &journal.root)? {
        if receipt.step == journal.key
            && !receipt.call_id.is_empty()
            && receipt.outcome == Outcome::Acknowledged
            && !receipt.checkpointed
            && messages
                .iter()
                .any(|message| message.tool_call_id.as_deref() == Some(&receipt.call_id))
        {
            receipt.checkpointed = true;
            store(&path, &receipt)?;
        }
    }
    Ok(())
}

pub(crate) fn resume_block(cwd: &Path, root: &str) -> io::Result<bool> {
    Ok(records(cwd, root)?
        .into_iter()
        .any(|(_, receipt)| match receipt.outcome {
            Outcome::Started | Outcome::Unknown => true,
            Outcome::Acknowledged => !receipt.checkpointed,
            Outcome::Rejected => false,
        }))
}

pub(crate) fn verify_checkpointed_writes(cwd: &Path, root: &str, step: &str) -> io::Result<usize> {
    let conflict = |message| io::Error::other(message);
    if resume_block(cwd, root)? {
        return Err(conflict("存在结果不明或尚未进入检查点的操作"));
    }
    let snapshot = crate::step_journal::saved_step(cwd, root, step)
        .ok_or_else(|| conflict("找不到可核对的步骤快照"))?;
    let mut verified = 0;
    for (_, receipt) in records(cwd, root)? {
        if receipt.step != step || receipt.outcome == Outcome::Rejected {
            continue;
        }
        let written = receipt
            .written_path
            .as_deref()
            .zip(receipt.expected.as_ref());
        let Some((path, expected)) = written.filter(|_| receipt.tool == "write" && !receipt.staged)
        else {
            return Err(conflict("此步骤包含暂存或尚未支持核实的操作"));
        };
        if !snapshot.messages.iter().any(|message| {
            message.role == latte_ai::models::Role::Tool
                && message.tool_call_id.as_deref() == Some(receipt.call_id.as_str())
        }) {
            return Err(conflict("步骤快照没有保存对应的工具结果"));
        }
        if file_hash(cwd, path).as_ref() != Some(expected) {
            return Err(conflict("工作区文件缺失或内容已变化，无法核实原写入"));
        }
        verified += 1;
    }
    if verified == 0 {
        return Err(conflict("此步骤没有可核实的本地写入"));
    }
    Ok(verified)
}

pub(crate) fn timeout_summary(cwd: &Path, root: &str) -> String {
    let records = match records(cwd, root) {
        Ok(records) if records.is_empty() => return String::new(),
        Ok(records) => records,
        Err(_) => return "无法读取工具执行回执，需核实。".into(),
    };
    let mut confirmed = 0;
    let mut staged = 0;
    let mut unresolved = 0;
    let mut uncheckpointed = 0;
    let mut ids = Vec::new();
    let mut verified_paths = Vec::new();
    let mut file_checks = 0;
    for (_, receipt) in records {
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
            uncheckpointed += usize::from(!receipt.checkpointed);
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
    format!("工具回执（抽查至多 8 个文件版本）：{confirmed} 次写入的文件内容已核实，{staged} 次仅核实暂存内容，{uncheckpointed} 次已返回但尚未进入检查点，{unresolved} 次结果不明。{affected}{verified}")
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
