//! Durable per-gate progress. A successful check closes its failure streak,
//! but never refunds the run's cumulative budget. Evidence retrieval has its
//! own counter and is not a failed verdict.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Progress {
    // Preserve the wire names used by older checkpoints.
    pub(super) iters: usize,
    #[serde(default)]
    pub(super) total: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) metric: Option<i64>,
}

impl Progress {
    fn passed(self) -> Self {
        Self {
            total: self.total,
            ..Self::default()
        }
    }

    fn rejected(self, metric: Option<i64>) -> Self {
        Self {
            iters: self.iters.saturating_add(1),
            total: self.total.saturating_add(1),
            metric,
        }
    }
}

impl CheckpointLog {
    pub(super) fn inherit_progress(&self, state: &CheckpointState) -> Result<(), String> {
        for (id, progress) in &state.loop_iters {
            self.save_progress(id, *progress)?;
        }
        Ok(())
    }

    pub(super) fn progress(&self, id: &str) -> Progress {
        self.loops.lock().get(id).copied().unwrap_or_default()
    }

    // Only the scheduler writes loop decisions (after joining a DAG wave).
    // Do not schedule more work if its reservation cannot be persisted.
    pub(super) fn save_progress(&self, id: &str, next: Progress) -> Result<(), String> {
        if self.progress(id) == next {
            return Ok(());
        }
        write_checkpoint_line(
            &self.cwd,
            &self.wf_id,
            &CheckpointRecord::LoopIter {
                wf_id: self.wf_id.clone(),
                step_id: id.into(),
                progress: next,
            },
            true,
        )
        .map_err(|e| format!("无法保存步骤 {id} 的返工进度：{e}"))?;
        self.loops.lock().insert(id.to_owned(), next);
        Ok(())
    }

    pub(super) fn reserve_evidence(
        &self,
        id: &str,
        used: usize,
        limit: usize,
    ) -> Result<(), String> {
        self.save_progress(
            id,
            Progress {
                iters: used,
                total: used,
                metric: Some(limit.saturating_sub(used) as i64),
            },
        )
    }
}
#[allow(clippy::too_many_arguments)]
pub(super) async fn loop_decision(
    wf: &WorkflowDef,
    step: &WorkflowStepDef,
    last_output: &str,
    ckpt: &CheckpointLog,
    vars: &HashMap<String, String>,
    review_engine: &Option<Arc<crate::advisor_monitor::AdvisorReviewEngine>>,
    ctx: &WorkflowRunContext,
    topic: &str,
) -> Result<LoopNav, String> {
    let Some(cond) = &step.loop_until else {
        return Ok(LoopNav::Advance);
    };
    let verdict = loop_verdict(step, last_output)?;
    // 显式声明了熔断标记的 step 才有「不可返工」终局；
    // 缺省一律返工（见 `loop_abort_on` 文档）。
    if let Some(marker) = &step.loop_abort_on {
        if matches_loop_marker(last_output, verdict, marker) {
            return Err(format!(
                "step '{}' 终止 workflow：{}",
                step.id,
                last_output.chars().take(500).collect::<String>()
            ));
        }
    }
    let previous = ckpt.progress(&step.id);
    if matches_loop_marker(last_output, verdict, cond) {
        ckpt.save_progress(&step.id, previous.passed())?;
        return Ok(LoopNav::Advance);
    }
    let metric_now = step
        .loop_progress_marker
        .as_deref()
        .and_then(|m| parse_progress_metric(last_output, m));
    let metric_prev = previous.metric;
    let narrowed = wf.name == "book_outline"
        && step.id == "review"
        && vars
            .get("outline_draft")
            .is_some_and(|draft| crate::code2book::review_narrowed(draft, last_output));
    let next = if narrowed {
        previous.passed()
    } else {
        previous
    }
    .rejected(metric_now);
    ckpt.save_progress(&step.id, next)?;
    let count = next.iters;
    let max = step.max_iterations.unwrap_or(3).min(10);
    // Across separate successful cycles, keep the same absolute ceiling as
    // the engine's longest supported loop. No reset on resume.
    if next.total >= 10 && count < 10 {
        return Err(format!(
            "step '{}' 累计拒绝已达 10 次，停止返工：{}",
            step.id,
            output_excerpt(last_output, 400)
        ));
    }
    if count >= max {
        // 仍在收敛（度量严格下降）且未到收敛上限 → 继续返工，不判死。
        if let (Some(cap), Some(now), Some(prev)) =
            (step.max_iterations_on_progress, metric_now, metric_prev)
        {
            let cap = cap.min(10);
            if now < prev && count < cap {
                let target_id = rework_target_id(step, last_output);
                let target_idx = wf
                    .steps
                    .iter()
                    .position(|s| s.id == target_id)
                    .expect("validate 已保证 loop_back_to/loop_back_routes 指向存在的 step");
                let marker = step.loop_progress_marker.as_deref().unwrap_or("");
                let _ = ctx.event_tx.send(ChatEvent::Status {
                    message: format!(
                        "↩ 第 {count} 轮返工（已达 max_iterations={max}，但「{marker}」\
                         {prev} → {now} 仍在收敛，放宽到 {cap} 轮）：跳回 '{target_id}' 重做"
                    ),
                });
                return Ok(LoopNav::Rework(target_idx));
            }
        }
        // 「不可放行」标记：gate 已给出带证据的硬拒绝
        // （如 VERDICT: REJECT），不许 advisor 复核把
        // 失败吞成成功，直接判死（见 loop_no_release_on）。
        if let Some(marker) = &step.loop_no_release_on {
            if matches_loop_marker(last_output, verdict, marker) {
                return Err(format!(
                    "step '{}' 循环条件「{cond}」在 {count} 次迭代后仍未满足\
                     （已达 max_iterations={max}），产出含不可放行标记「{marker}」\
                     （跳过 advisor 复核），最后一次产出摘要：{}",
                    step.id,
                    last_output.chars().take(200).collect::<String>()
                ));
            }
        }
        // 判死前最后一道 advisor 语义复核：把「被返工的那份
        // 产出」+「未消化的评审意见」交给 advisor，判定实质
        // 合格则放行进入下游（见 loop_exhausted_last_resort_review）。
        let target_id = rework_target_id(step, last_output);
        let artifact = wf
            .steps
            .iter()
            .find(|s| s.id == target_id)
            .and_then(|s| s.output_key.as_ref())
            .and_then(|k| vars.get(k).cloned())
            .unwrap_or_default();
        if loop_exhausted_last_resort_review(
            review_engine,
            &ctx.event_tx,
            topic,
            &step.id,
            cond,
            count,
            &artifact,
            last_output,
        )
        .await
        {
            ckpt.save_progress(&step.id, next.passed())?;
            return Ok(LoopNav::Advance);
        }
        let summary: String = last_output.chars().take(200).collect();
        return Err(format!(
            "step '{}' 循环条件「{cond}」在 {count} 次迭代后仍未满足\
             （已达 max_iterations={max}），最后一次产出摘要：{summary}",
            step.id
        ));
    }
    let target_id = rework_target_id(step, last_output);
    let target_idx = wf
        .steps
        .iter()
        .position(|s| s.id == target_id)
        .expect("validate 已保证 loop_back_to/loop_back_routes 指向存在的 step");
    let round = if wf.name == "book_outline" && step.id == "review" {
        let detail = if narrowed { "待修范围缩小，连续拒绝重新计数" } else { "连续拒绝" };
        format!("第 {} 轮返工（{detail} {count}/{max}，累计拒绝 {}/10）", next.total, next.total)
    } else {
        format!("第 {count} 轮返工")
    };
    let _ = ctx.event_tx.send(ChatEvent::Status {
        message: format!("↩ {round}，step '{}' 未满足「{cond}」，跳回 '{target_id}' 重做", step.id),
    });
    Ok(LoopNav::Rework(target_idx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_progress_and_evidence_survive_two_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let start = |id| CheckpointLog::new(cwd, id, "gate", "t", vec![], None);
        let first = start("wf-gate-1");
        let legacy = serde_json::from_value::<CheckpointRecord>(serde_json::json!({
            "type":"loop_iter", "wf_id":"wf-gate-1", "step_id":"check", "iters":2, "metric":1
        }))
        .unwrap();
        write_checkpoint_line(cwd, "wf-gate-1", &legacy, true).unwrap();
        first.reserve_evidence("evidence", 2, 3).unwrap();
        let second = start("wf-gate-2");
        second
            .inherit_progress(&load_checkpoint(cwd, "wf-gate-1").unwrap())
            .unwrap();
        let progress = second.progress("check");
        assert_eq!(
            progress,
            Progress {
                iters: 2,
                total: 2,
                metric: Some(1)
            }
        );
        second.save_progress("check", progress.passed()).unwrap();
        let third = start("wf-gate-3");
        third
            .inherit_progress(&load_checkpoint(cwd, "wf-gate-2").unwrap())
            .unwrap();
        assert_eq!(
            third.progress("check").rejected(Some(4)),
            Progress {
                iters: 1,
                total: 3,
                metric: Some(4)
            }
        );
        assert_eq!(third.progress("evidence"), first.progress("evidence"));
    }
}
