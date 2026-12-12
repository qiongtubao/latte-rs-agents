//! Commit protocol for a journaled builtin write on the workspace filesystem.

use std::fs::{self, File, Metadata, OpenOptions};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::sync::Arc;

use latte_rs_agent_tools::{error::ToolError, types::Tool};

use super::*;

tokio::task_local! {
    pub(super) static RECEIPT: (PathBuf, PathBuf);
}

pub(crate) fn wrap(mut tool: Tool) -> Tool {
    let builtin = tool.handler;
    tool.handler = Arc::new(move |input, ctx| {
        let builtin = builtin.clone();
        let receipt = RECEIPT.try_with(Clone::clone).ok();
        Box::pin(async move {
            if let Some((cwd, receipt)) = receipt {
                // A cancelled preparation may finish creating a temporary
                // file, but only the caller that receives it can publish it.
                let prepare_input = input.clone();
                let prepared =
                    tokio::task::spawn_blocking(move || prepare(&cwd, &receipt, &prepare_input))
                        .await
                        .map_err(|error| ToolError::execution_str("write", error.to_string()))?
                        .map_err(write_error)?;
                if let Some(mut prepared) = prepared {
                    // This section must stay with the caller. A timed-out
                    // worker must never overwrite the caller's final receipt
                    // or publish the target after reporting cancellation.
                    prepared.record_intent().map_err(write_error)?;
                    let published = prepared.publish().map_err(write_error)?;
                    return tokio::task::spawn_blocking(move || published.finish())
                        .await
                        .map_err(|error| ToolError::execution_str("write", error.to_string()))?
                        .map_err(write_error);
                }
            }
            builtin(input, ctx).await
        })
    });
    tool
}

fn write_error(error: io::Error) -> ToolError {
    ToolError::execution_str("write", error.to_string())
}

struct Prepared {
    root: PathBuf,
    receipt: PathBuf,
    record: Receipt,
    temporary: tempfile::NamedTempFile,
    target: PathBuf,
    prior: Option<Metadata>,
    intent: WriteIntent,
}

struct Published {
    root: PathBuf,
    parent: PathBuf,
    reply: Value,
}

impl Published {
    fn finish(self) -> io::Result<Value> {
        sync_directories(&self.root, &self.parent)?;
        Ok(self.reply)
    }
}

fn prepare(cwd: &Path, receipt: &Path, input: &Value) -> io::Result<Option<Prepared>> {
    let (Some(path), Some(content)) = (input["path"].as_str(), input["content"].as_str()) else {
        return Ok(None);
    };
    let Some(relative) = requested_relative(cwd, Path::new(path)) else {
        return Ok(None);
    };
    if content.len() > MAX_VERIFIABLE_WRITE {
        return Ok(None);
    }
    let record = read_receipt(receipt)?;
    if record.outcome != Outcome::Started
        || record.requested_path.as_ref() != Some(&relative)
        || record.expected.as_deref()
            != Some(&hex(ring::digest::digest(
                &ring::digest::SHA256,
                content.as_bytes(),
            )))
    {
        // Outer wrappers can change the physical destination, e.g. staging.
        return Ok(None);
    }
    let root = cwd.canonicalize()?;
    let target = root.join(&relative);
    let Some(parent) = target.parent() else {
        return Ok(None);
    };
    // Preserve the builtin's handling of symlinks, including symlinked parents.
    // Check existing ancestors before creating any directories.
    let mut existing = parent;
    while !existing.try_exists()? {
        existing = existing
            .parent()
            .ok_or_else(|| io::Error::other("missing write parent"))?;
    }
    if existing.canonicalize()? != existing {
        return Ok(None);
    }
    let journal = receipt.parent().expect("effect receipt parent");
    if !journal.canonicalize()?.starts_with(&root)
        || journal.metadata()?.dev() != existing.metadata()?.dev()
    {
        return Ok(None);
    }
    let Ok(parent_dir) = File::open(existing) else {
        return Ok(None);
    };
    let inherited = parent_dir.metadata()?;
    if has_extended_metadata(&parent_dir) {
        return Ok(None);
    }
    let prior = existing_target(&target)?;
    let overwrite = input["overwrite"].as_bool().unwrap_or(true);
    if let Some(prior) = &prior {
        if !overwrite || !prior.is_file() || prior.nlink() != 1 || prior.mode() & 0o6000 != 0 {
            return Ok(None);
        }
        // Atomic replacement also needs to respect the existing file's write
        // access. Opening without truncate checks access without changing it.
        let current = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&target)?;
        if has_extended_metadata(&current) {
            return Ok(None);
        }
    }
    if input["createDirs"].as_bool().unwrap_or(true) {
        fs::create_dir_all(parent)?;
    }
    if parent.canonicalize()? != parent {
        return Err(io::Error::other("write parent changed during preparation"));
    }
    let mut temporary = tempfile::Builder::new()
        .prefix(".write-preparation.")
        .permissions(fs::Permissions::from_mode(0o666))
        .tempfile_in(journal)?;
    let metadata = temporary.as_file().metadata()?;
    if let Some(prior) = &prior {
        if metadata.uid() != prior.uid() || metadata.gid() != prior.gid() {
            return Ok(None);
        }
    } else if inherited.mode() & 0o2000 != 0 && metadata.gid() != inherited.gid() {
        return Ok(None);
    }
    temporary.write_all(content.as_bytes())?;
    if let Some(prior) = &prior {
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(prior.mode() & 0o1777))?;
    }
    temporary.as_file().sync_all()?;
    // Include freshly created journal ancestors before the intent can be
    // used to publish. The later intent receipt sync also covers its link.
    sync_directories(&root, journal)?;
    let intent = WriteIntent {
        target: relative,
        reply: serde_json::json!({
            "success": true,
            "path": path,
            "bytesWritten": content.len(),
            "created": prior.is_none(),
        }),
    };
    Ok(Some(Prepared {
        root,
        receipt: receipt.to_owned(),
        record,
        temporary,
        target,
        prior,
        intent,
    }))
}

impl Prepared {
    fn record_intent(&mut self) -> io::Result<()> {
        fs::hard_link(self.temporary.path(), witness(&self.receipt))?;
        self.record.write_intent = Some(WriteIntent {
            target: self.intent.target.clone(),
            reply: self.intent.reply.clone(),
        });
        store(&self.receipt, &self.record)
    }

    fn publish(self) -> io::Result<Published> {
        let parent = self
            .target
            .parent()
            .expect("prepared target parent")
            .to_owned();
        if parent.canonicalize()? != parent {
            return Err(io::Error::other("write parent changed before publication"));
        }
        if let Some(prior) = &self.prior {
            if !existing_target(&self.target)?.is_some_and(|current| {
                same_file(prior, &current)
                    && (prior.ctime(), prior.ctime_nsec())
                        == (current.ctime(), current.ctime_nsec())
            }) {
                return Err(io::Error::other("write target changed before publication"));
            }
            self.temporary
                .persist(&self.target)
                .map_err(|error| error.error)?;
        } else {
            self.temporary
                .persist_noclobber(&self.target)
                .map_err(|error| error.error)?;
        }
        Ok(Published {
            root: self.root,
            parent,
            reply: self.intent.reply,
        })
    }
}

fn existing_target(target: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(target) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn has_extended_metadata(file: &File) -> bool {
    // Replacement does not preserve the old inode's xattrs or ACLs. A null
    // buffer with length zero asks the OS for their size without reading them.
    #[cfg(target_os = "linux")]
    let count = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0) };
    #[cfg(target_os = "macos")]
    let count = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0, 0) };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    return count != 0;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = file;
        true
    }
}

fn same_file(first: &Metadata, second: &Metadata) -> bool {
    first.is_file()
        && second.is_file()
        && first.dev() == second.dev()
        && first.ino() == second.ino()
}

fn witness(receipt: &Path) -> PathBuf {
    receipt.with_extension("write-inode")
}

pub(super) fn remove_witness(receipt: &Path) {
    let _ = fs::remove_file(witness(receipt));
}

pub(super) fn sync_target(cwd: &Path, relative: &Path) -> io::Result<()> {
    let root = cwd.canonicalize()?;
    let target = root.join(relative);
    sync_directories(&root, target.parent().expect("prepared target parent"))
}

fn sync_directories(root: &Path, dir: &Path) -> io::Result<()> {
    // Include freshly created ancestors. A durable file and leaf directory
    // are insufficient if the directory itself could vanish after reboot.
    let dir = dir.canonicalize()?;
    if !dir.starts_with(root) {
        return Err(io::Error::other("write directory moved outside workspace"));
    }
    for path in dir.ancestors().take_while(|path| path.starts_with(root)) {
        File::open(path)?.sync_all()?;
    }
    Ok(())
}

pub(super) fn recover(cwd: &Path, path: &Path, receipt: &mut Receipt) {
    if !receipt.is_write() || !matches!(receipt.outcome, Outcome::Started | Outcome::Unknown) {
        return;
    }
    let Some(intent) = &receipt.write_intent else {
        return;
    };
    if receipt.requested_path.as_ref() != Some(&intent.target)
        || workspace_relative(cwd, &intent.target).as_ref() != Some(&intent.target)
        || !has_published_inode(cwd, path, intent, receipt.expected.as_deref()).unwrap_or(false)
    {
        return;
    }
    receipt.outcome = Outcome::Acknowledged;
    receipt.written_path = Some(intent.target.clone());
    receipt.write_reply = Some(intent.reply.clone());
}

fn has_published_inode(
    cwd: &Path,
    receipt: &Path,
    intent: &WriteIntent,
    expected: Option<&str>,
) -> io::Result<bool> {
    let open = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    };
    let proof = open(&witness(receipt))?;
    let target = open(&cwd.join(&intent.target))?;
    Ok(same_file(&proof.metadata()?, &target.metadata()?)
        && expected.is_some()
        && hash_open_file(target).as_deref() == expected)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use latte_ai::models::{Message, ToolCall};
    use serde_json::json;

    fn journal(cwd: &Path) -> StepJournalCfg {
        StepJournalCfg {
            cwd: cwd.to_owned(),
            root: "wf-writer-100".into(),
            key: "writer:draft:worker".into(),
            prompt: "write the draft".into(),
        }
    }

    #[tokio::test]
    async fn builtin_write_restores_exact_native_reply_when_runner_drops_before_ack() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let journal = journal(cwd);
        let target = cwd.join("docs/draft.md");
        let args = json!({"path": target, "content": "正文", "overwrite": false});
        let call = ToolCall {
            id: "original-write".into(),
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
        let manager = crate::controller::build_tool_manager_at(cwd, &["write".into()])
            .await
            .unwrap();
        let op = Operation::begin(&journal, "write", "original-write", &args).unwrap();
        let witness = witness(&op.path);
        let actual = op
            .execute(cwd, manager.execute("write", args, None))
            .await
            .unwrap();
        assert_eq!(
            actual,
            json!({
                "path": target, "success": true, "bytesWritten": 6, "created": true,
            })
        );
        let original = fs::metadata(&target).unwrap();
        assert!(same_file(&original, &fs::metadata(&witness).unwrap()));
        assert_eq!(read_receipt(&op.path).unwrap().outcome, Outcome::Started);
        drop(op);

        assert!(!has_uncertain_operations(cwd, &journal.root).unwrap());
        assert_eq!(
            acknowledged_write_steps(cwd, &journal.root).unwrap(),
            [journal.key.clone()]
        );
        assert!(resume_block(cwd, &journal.root).unwrap());
        assert!(timeout_summary(cwd, &journal.root).contains("1 次写入的文件内容已核实"));
        for _ in 0..2 {
            assert_eq!(
                verify_writes_for_resume(cwd, &journal.root, &journal.key).unwrap(),
                1
            );
            let saved = crate::step_journal::saved_step(cwd, &journal.root, &journal.key).unwrap();
            assert_eq!(saved.messages.len(), 3);
            assert_eq!(saved.tool_count, 1);
            assert_eq!(
                saved.messages[2].tool_call_id.as_deref(),
                Some("original-write")
            );
            assert_eq!(
                serde_json::from_str::<Value>(&saved.messages[2].as_text()).unwrap(),
                actual
            );
            assert!(!resume_block(cwd, &journal.root).unwrap());
            assert!(same_file(&original, &fs::metadata(&target).unwrap()));
        }
        assert!(!witness.exists());
    }

    #[test]
    fn unpublished_intent_and_unrelated_same_content_never_unlock_resume() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let journal = journal(cwd);
        let target = cwd.join("draft.md");
        let args = json!({"path": target, "content": "expected"});
        fs::write(&target, "expected").unwrap();
        let op = Operation::begin(&journal, "write", "write-1", &args).unwrap();
        let mut prepared = prepare(cwd, &op.path, &args).unwrap().unwrap();
        prepared.record_intent().unwrap();
        // Intent is durable, but a crash before rename leaves the original inode.
        drop(prepared);
        assert!(has_uncertain_operations(cwd, &journal.root).unwrap());
        assert!(verify_writes_for_resume(cwd, &journal.root, &journal.key).is_err());
    }

    #[test]
    fn an_external_change_or_replacement_invalidates_the_publication_proof() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let journal = journal(cwd);
        let target = cwd.join("draft.md");
        let args = json!({"path": target, "content": "expected"});
        let op = Operation::begin(&journal, "write", "write-1", &args).unwrap();
        let mut prepared = prepare(cwd, &op.path, &args).unwrap().unwrap();
        prepared.record_intent().unwrap();
        prepared.publish().unwrap();
        assert!(!has_uncertain_operations(cwd, &journal.root).unwrap());

        fs::write(&target, "changed").unwrap();
        assert!(has_uncertain_operations(cwd, &journal.root).unwrap());
        fs::remove_file(&target).unwrap();
        fs::write(&target, "expected").unwrap();
        assert!(has_uncertain_operations(cwd, &journal.root).unwrap());
        assert!(verify_writes_for_resume(cwd, &journal.root, &journal.key).is_err());
    }

    #[test]
    fn late_tool_error_preserves_proof_for_a_published_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let journal = journal(cwd);
        let target = cwd.join("draft.md");
        let args = json!({"path": target, "content": "new draft"});
        fs::write(&target, "old draft").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let op = Operation::begin(&journal, "write", "write-1", &args).unwrap();
        let path = op.path.clone();
        let mut prepared = prepare(cwd, &path, &args).unwrap().unwrap();
        prepared.record_intent().unwrap();
        let result = prepared.publish().unwrap().finish().unwrap();
        assert_eq!(result["created"], false);
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o640);
        op.finish(cwd, &args, &Err(ToolError::other("late error")))
            .unwrap();
        assert_eq!(read_receipt(&path).unwrap().outcome, Outcome::Unknown);
        assert!(!has_uncertain_operations(cwd, &journal.root).unwrap());
        assert!(witness(&path).exists());
    }

    #[test]
    fn a_rewritten_staging_destination_is_ineligible_for_live_write_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let journal = journal(cwd);
        let args = json!({"path": cwd.join("draft.md"), "content": "expected"});
        let op = Operation::begin(&journal, "write", "write-1", &args).unwrap();
        let rewritten = json!({"path": cwd.join(".latte/staging/draft.md"), "content": "expected"});
        assert!(prepare(cwd, &op.path, &rewritten).unwrap().is_none());
        assert!(!witness(&op.path).exists());
    }
}
