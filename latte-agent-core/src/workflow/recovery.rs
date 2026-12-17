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
                // Keep the reservation on its original side of the replacement.
                for (gate, (record, repair)) in &state.assembly_repairs {
                    if *record == index {
                        append(CheckpointRecord::AssemblyRepair {
                            wf_id: id.clone(),
                            step_id: gate.clone(),
                            repair: repair.clone(),
                        })?;
                    }
                }
            }
            for (index, receipt) in state.draft_batches.iter().enumerate() {
                append(CheckpointRecord::DraftBatch {
                    wf_id: id.clone(), index, receipt: receipt.clone(),
                })?;
            }
            for (index, receipt) in state.review_batches.iter().enumerate() {
                append(CheckpointRecord::ReviewBatch {
                    wf_id: id.clone(),
                    index,
                    receipt: receipt.clone(),
                })?;
            }
            for feedback in state.branch_retries.values() {
                append(CheckpointRecord::BranchRetry {
                    wf_id: id.clone(),
                    feedback: feedback.clone(),
                })?;
            }
            if !state.retry_pending.is_empty() {
                append(CheckpointRecord::SerialRetry {
                    wf_id: id.clone(),
                    pending: state.retry_pending.clone(),
                    feedback: state.retry_feedback.clone(),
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
                    gate_targets: route.map(|r| r.gate_targets.clone()).unwrap_or_default(),
                })?;
            }
            for (step_id, files) in &state.pending_invalidation {
                append(CheckpointRecord::Invalidation {
                    wf_id: id.clone(), step_id: step_id.clone(), files: files.clone(),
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
            &[],
        );
        log.publish_resume(meta, None, state).unwrap();
        log
    }
}

/// A completed Step normally bypasses dispatch entirely. Recheck file-backed
/// aggregates before copying the snapshot or accepting any dependent writes.
pub(super) fn refresh_completed_files(
    wf: &WorkflowDef,
    state: &mut CheckpointState,
    topic: &str,
    ctx: &WorkflowRunContext,
) -> Result<(), String> {
    if !wf.steps.iter().any(|s| s.fan_out.as_ref().is_some_and(|f| f.skip_fresh.is_some())) {
        return Ok(());
    }
    let mut vars = dag_initial_vars(topic, ctx);
    let pending = dag_invalidated_steps(wf, state);
    let mut invalid = std::collections::HashSet::new();
    for wave in state.completed_waves(wf)? {
        for &index in &wave {
            let (id, key, output) = &state.completed[index];
            if pending.contains(id) || invalid.contains(id) {
                continue;
            }
            let Some(step) = wf.steps.iter().find(|s| s.id == *id && s.output_key == *key) else {
                continue;
            };
            if let Some(fan) = step.fan_out.as_ref().filter(|f| f.skip_fresh.is_some()) {
                if dag_step_enabled(wf, step, &vars).0 {
                    let items = load_fan_out_items(fan, &vars, &ctx.cwd)?;
                    if state.fan_out_inputs.get(id).is_some_and(|digest| {
                        digest != &crate::step_journal::parallel_input_digest(&items)
                    }) {
                        return Err(format!("步骤 '{id}' 扇出输入已变化，不能复用原分支结果"));
                    }
                    let rejected = state.failed_fan_out.get(id);
                    let current = items.iter().map(|(item, _)| {
                        if rejected.is_some_and(|failed| failed.contains_key(item)) {
                            return None;
                        }
                        fresh_fan_out_output(fan, &vars, &ctx.cwd, item)
                    }).collect::<Option<Vec<_>>>().map(|parts| parts.join("\n\n"));
                    if current.as_ref() != Some(output) {
                        let mut affected = dag_descendants(wf, std::collections::HashSet::from([id.clone()]));
                        if let Some(joined) = current {
                            // Only the aggregate changed. No writer needs to run.
                            affected.remove(id);
                            state.completed[index].2 = joined;
                        }
                        invalid.extend(affected);
                    }
                }
            }
        }
        for index in wave {
            let (id, key, _) = &state.completed[index];
            if !pending.contains(id) && !invalid.contains(id)
                && wf.steps.iter().any(|step| step.id == *id && step.output_key == *key)
            {
                state.publish_completed(index, &mut vars);
            }
        }
    }
    if !invalid.is_empty() {
        state.retain_completed(|id, _| !invalid.contains(id));
        state.fan_out.retain(|id, _| !invalid.contains(id));
        // Re-run the launch checks with the newly pending branches. A stale
        // file does not grant permission to replay a write.
        validate_parallel_launch(wf, state, &ctx.merged)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_copy_never_publishes_a_prefix_and_can_retry() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let original = CheckpointLog::new(cwd, "wf-original", "book", "topic", vec![], None);
        original.record_step("write", Some("draft"), "draft").unwrap();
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
        next.record_step("review", None, "pass").unwrap();
        assert_eq!(load_checkpoint(cwd, "wf-next").unwrap().completed.len(), 2);
    }

    #[test]
    fn collision_preserves_existing_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let id = "wf-existing";
        let original = CheckpointLog::new(cwd, id, "book", "topic", vec![], None);
        original.record_step("write", None, "kept").unwrap();
        let before = std::fs::read(checkpoint_path(cwd, id)).unwrap();
        let err = publish(cwd, id, |writer| writer.write_all(b"replacement")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(checkpoint_path(cwd, id)).unwrap(), before);
        assert_eq!(load_checkpoint(cwd, id).unwrap().completed[0].2, "kept");
    }
}
