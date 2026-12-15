//! Publish the inherited checkpoint as a unit. A prefix of the old steps
//! without its decisions, answers or child bindings is not resumable.
use super::*;
use std::io::{self, Write};

fn publish(
    cwd: &Path,
    id: &str,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let dir = checkpoint_dir(cwd);
    std::fs::create_dir_all(&dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    {
        let mut writer = io::BufWriter::new(tmp.as_file_mut());
        write(&mut writer)?;
        writer.flush()?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(checkpoint_path(cwd, id))
        .map_err(|e| e.error)?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

impl CheckpointLog {
    pub(super) fn publish_resume(
        &self,
        meta: CheckpointRecord,
        policy: Option<CheckpointRecord>,
        state: &CheckpointState,
    ) -> Result<(), String> {
        let id = &self.wf_id;
        publish(&self.cwd, id, |writer| {
            let mut append = |record: CheckpointRecord| -> io::Result<()> {
                serde_json::to_writer(&mut *writer, &record)?;
                writer.write_all(b"\n")
            };
            append(meta)?;
            if let Some(policy) = policy {
                append(policy)?;
            }
            for (index, (step_id, output_key, output)) in state.completed.iter().enumerate() {
                append(CheckpointRecord::Step {
                    wf_id: id.clone(),
                    workflow_name: self.workflow_name.clone(),
                    topic: self.topic.clone(),
                    step_id: step_id.clone(),
                    output_key: output_key.clone(),
                    output: output.clone(),
                    exports: state.exports.get(&index).cloned(),
                    decision: None, // The complete snapshot includes the latest LoopIter below.
                    finished_at: now_secs(),
                })?;
            }
            // Routes bind to the last matching Step. A completed Step also
            // clears its child binding, so both record types must follow Steps.
            for (step_id, progress) in &state.loop_iters {
                let route = state.rework_routes.get(step_id);
                append(CheckpointRecord::LoopIter {
                    wf_id: id.clone(),
                    step_id: step_id.clone(),
                    progress: *progress,
                    rework_to: route.map(|r| r.target.clone()),
                    rework_policy: route.and_then(|r| r.policy.clone()),
                })?;
            }
            for (step_id, binding) in &state.nested {
                append(CheckpointRecord::Nested {
                    wf_id: id.clone(),
                    step_id: step_id.clone(),
                    binding: binding.clone(),
                })?;
            }
            for (question, answer) in &state.answers {
                append(CheckpointRecord::Answer {
                    wf_id: id.clone(),
                    role: "(resumed)".into(),
                    question: question.clone(),
                    answer: answer.clone(),
                    answered_at: now_secs(),
                })?;
            }
            for (step_id, digest) in &state.fan_out_inputs {
                append(CheckpointRecord::FanOutInput {
                    wf_id: id.clone(),
                    step_id: step_id.clone(),
                    digest: digest.clone(),
                })?;
            }
            // Retain negative results too. Otherwise another interruption
            // could let skip_fresh accept a file left by a failed writer.
            let successes = state.fan_out.iter().flat_map(|(step, items)| {
                items.iter().map(move |(id, output)| (step, id, output, false))
            });
            let failures = state.failed_fan_out.iter().flat_map(|(step, items)| {
                items.iter().map(move |(id, output)| (step, id, output, true))
            });
            for (step, item, output, failed) in successes.chain(failures) {
                append(CheckpointRecord::FanOutItem {
                    wf_id: id.clone(),
                    workflow_name: self.workflow_name.clone(),
                    topic: self.topic.clone(),
                    step_id: step.clone(),
                    item_id: item.clone(),
                    failed: Some(failed),
                    output: output.clone(),
                    finished_at: now_secs(),
                })?;
            }
            Ok(())
        })
        .map_err(|error| format!("无法发布续跑检查点 {id}：{error}"))?;
        self.loops.lock().clone_from(&state.loop_iters);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn resume_for_test(cwd: &Path, id: &str, state: &CheckpointState) -> Self {
        let (log, meta) = Self::prepare(
            cwd,
            id,
            &state.workflow_name,
            &state.topic,
            state.completed.iter().map(|s| s.0.clone()),
            None,
            None,
        );
        log.publish_resume(meta, None, state).unwrap();
        log
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_copy_never_publishes_a_prefix_and_can_retry() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let original = CheckpointLog::new(cwd, "wf-original", "book", "topic", vec![], None);
        original.record_step("write", Some("draft"), "draft");
        let source = checkpoint_path(cwd, "wf-original");
        let bytes = std::fs::read(&source).unwrap();
        let dest = checkpoint_path(cwd, "wf-next");
        let err = publish(cwd, "wf-next", |writer| {
            writer.write_all(&bytes)?;
            writer.flush()?;
            assert!(!dest.exists());
            Err(io::Error::other("interrupted before loop counters"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("interrupted"));
        assert!(!dest.exists());
        assert_eq!(std::fs::read(&source).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(checkpoint_dir(cwd)).unwrap().count(), 1);
        let state = load_checkpoint(cwd, "wf-original").unwrap();
        let next = CheckpointLog::resume_for_test(cwd, "wf-next", &state);
        next.record_step("review", None, "pass");
        assert_eq!(load_checkpoint(cwd, "wf-next").unwrap().completed.len(), 2);
    }

    #[test]
    fn collision_preserves_existing_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let id = "wf-existing";
        let original = CheckpointLog::new(cwd, id, "book", "topic", vec![], None);
        original.record_step("write", None, "kept");
        let before = std::fs::read(checkpoint_path(cwd, id)).unwrap();
        let err = publish(cwd, id, |writer| writer.write_all(b"replacement")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(checkpoint_path(cwd, id)).unwrap(), before);
        assert_eq!(load_checkpoint(cwd, id).unwrap().completed[0].2, "kept");
    }
}
