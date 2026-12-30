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
    fn evidence(used: usize, limit: usize) -> Self {
        Self {
            iters: used,
            total: used,
            metric: Some(limit.saturating_sub(used) as i64),
        }
    }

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

/// Bind the reservation to the original artifact, not just its name. A file
/// replaced while the run is interrupted belongs to a later attempt.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct RejectedFile {
    id: String,
    stamp: Vec<u8>,
}

fn artifact_stamp(cwd: &Path, rel: &str) -> Result<Option<Vec<u8>>, String> {
    let path = lexical_workspace_rel(rel).ok_or_else(|| format!("无效的返工路径：{rel}"))?;
    let full = cwd.join(&path);
    let meta = match std::fs::symlink_metadata(&full) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Err(format!("返工产物不是普通文件：{path}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("无法检查返工产物 {path}：{e}")),
    };
    let modified = meta.modified().map_err(|e| format!("无法检查返工产物 {path}：{e}"))?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(&serde_json::to_vec(&(&path, modified)).map_err(|e| e.to_string())?);
    hash.update(&std::fs::read(&full).map_err(|e| format!("无法读取返工产物 {path}：{e}"))?);
    Ok(Some(hash.finish().as_ref().to_vec()))
}

fn artifact_path(template: &str, vars: &HashMap<String, String>, id: &str) -> Result<String, String> {
    if !is_safe_target_id(id) {
        return Err(format!("无效的返工目标：{id:?}"));
    }
    Ok(render_workflow_template(template, vars, Some(("target", id))))
}

pub(super) fn rejected_files<'a>(
    cwd: &Path,
    template: &str,
    vars: &HashMap<String, String>,
    ids: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<RejectedFile>, String> {
    let mut files = Vec::new();
    let mut seen = BTreeSet::new();
    for id in ids {
        let path = artifact_path(template, vars, id)?;
        if seen.insert(path.clone()) {
            if let Some(stamp) = artifact_stamp(cwd, &path)? {
                files.push(RejectedFile { id: id.into(), stamp });
            }
        }
    }
    Ok(files)
}

impl CheckpointLog {
    /// Called only after a durable decision, including when recovering a
    /// checkpoint between the reservation and its completion receipt.
    pub(super) fn invalidate_reserved(
        &self,
        step: &WorkflowStepDef,
        target: &str,
        vars: &HashMap<String, String>,
        files: &[RejectedFile],
        ctx: &WorkflowRunContext,
    ) -> Result<(), String> {
        if files.is_empty() {
            return Ok(());
        }
        let template = step.gate_invalidate.as_ref()
            .filter(|rule| rule.rework == target).map(|rule| &rule.path)
            .or_else(|| step.collect_plan_tasks.as_ref()?.on_fail.as_ref()
                .filter(|rule| rule.rework == target).map(|rule| &rule.invalidate))
            .ok_or_else(|| format!("步骤 '{}' 缺少匹配的定向返工规则", step.id))?;
        let mut removed = Vec::new();
        for file in files {
            let path = artifact_path(template, vars, &file.id)?;
            if artifact_stamp(&self.cwd, &path)?.as_ref() != Some(&file.stamp) {
                continue;
            }
            let (mut deleted, failed) = remove_cwd_files(&self.cwd, std::slice::from_ref(&path));
            if !failed.is_empty() {
                return Err(format!("步骤 '{}' 无法失效返工产物 {path}", step.id));
            }
            removed.append(&mut deleted);
        }
        write_checkpoint_line(&self.cwd, &self.wf_id, &CheckpointRecord::Invalidation {
            wf_id: self.wf_id.clone(), step_id: step.id.clone(), files: Vec::new(),
        }, true).map_err(|e| format!("无法保存返工产物失效回执：{e}"))?;
        let _ = ctx.event_tx.send(ChatEvent::Status {
            message: format!("[workflow '{}'] 定向返工：失效 {} 个产物 {removed:?}", self.workflow_name, removed.len()),
        });
        Ok(())
    }
}

/// A serial verdict and its budget charge share one JSONL line. Recovery
/// cannot observe the output without its routing decision, or vice versa.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Decision {
    pub progress: Progress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Progress>,
    pub target: Option<String>,
    pub policy: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) files: Vec<RejectedFile>,
    // Repeated targets must escalate even when no file existed to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) gate_targets: Vec<String>,
}

// This identifies candidate DAGs only. Inherited grants are resolved and
// checked against the saved tool policy before any branch can resume.
pub(super) fn repair_dag_shape(wf: &WorkflowDef) -> bool {
    generic_parallel_recovery(wf)
        && !wf.staging
        && wf.steps.iter().any(|s| {
            s.loop_until.is_some() || s.fan_out.as_ref().is_some_and(|fan| fan.tolerate_failures)
        })
        && wf.steps.iter().all(|s| {
            (s.max_tool_calls == Some(0) || s.tools.iter().all(|tool| parallel_read_tool(tool)))
                && s.fan_out.as_ref().is_none_or(|fan| {
                    s.loop_until.is_none() && fan.skip_fresh.is_none()
                })
                && s.book_action.is_none()
                && s.export.is_empty()
                && model_branch(s)
        })
}

// A gate invalidates every earlier item on the affected paths. A later
// interruption may leave only some replacements, even with identical IDs.
// Compare positions before retain_completed renumbers the Step records.
pub(super) fn item_cutoffs(wf: &WorkflowDef, state: &CheckpointState) -> HashMap<String, usize> {
    let mut cutoffs = HashMap::new();
    for route in state.rework_routes.values() {
        for id in dag_descendants(wf, std::collections::HashSet::from([route.target.clone()])) {
            let cutoff = cutoffs.entry(id).or_insert(route.record);
            *cutoff = (*cutoff).max(route.record);
        }
    }
    cutoffs
}

pub(super) fn current_item(
    positions: &HashMap<String, HashMap<String, usize>>,
    cutoffs: &HashMap<String, usize>, step: &str, id: &str,
) -> bool {
    cutoffs.get(step).is_none_or(|cutoff| {
        positions.get(step).and_then(|p| p.get(id)).is_some_and(|p| p > cutoff)
    })
}

pub(super) fn prune_fan_out(
    wf: &WorkflowDef,
    state: &mut CheckpointState,
    invalid: &std::collections::HashSet<String>,
) {
    let cutoffs = item_cutoffs(wf, state);
    for step in wf.steps.iter().filter(|s| s.fan_out.is_some()) {
        // A pending prerequisite may still change the rendered task.
        if step.depends_on.iter().any(|id| invalid.contains(id)) {
            state.fan_out.remove(&step.id);
            state.failed_fan_out.remove(&step.id);
            continue;
        }
        let keep = |id: &str| current_item(&state.fan_out_positions, &cutoffs, &step.id, id);
        if let Some(items) = state.fan_out.get_mut(&step.id) {
            items.retain(|(id, _)| keep(id));
        }
        if let Some(items) = state.failed_fan_out.get_mut(&step.id) {
            items.retain(|id, _| keep(id));
        }
    }
}

pub(super) fn model_branch(step: &WorkflowStepDef) -> bool {
    !step.declared_roles().is_empty()
        && step.workflow.is_none()
        && step.submit_plan_from.is_none()
        && step.gate_from.is_none()
        && step.collect_plan_tasks.is_none()
        && !step.require_plan_submit
}

// Keep each speaker's tools separate. A union would miss a grant moving
// between speakers. None means a role is missing, not an empty allowlist.
pub(super) fn dag_tools(
    wf: &WorkflowDef,
    config: &AgentConfig,
) -> Vec<(String, String, Option<BTreeSet<String>>)> {
    let mut grants = Vec::new();
    for step in wf.steps.iter().filter(|s| s.max_tool_calls != Some(0)) {
        for role in step.declared_roles() {
            let tools = config.roles.get(&role).map(|template| {
                let (effective, _) = effective_step_tools(&template.allowed_tools(), &step.tools);
                effective.into_iter().collect()
            });
            grants.push((step.id.clone(), role, tools));
        }
    }
    grants
}

pub(super) fn validate_dag_routes(wf: &WorkflowDef, state: &CheckpointState) -> Result<(), String> {
    for step in &wf.steps {
        let Some(cond) = &step.loop_until else {
            continue;
        };
        let progress = state.loop_iters.get(&step.id).copied().unwrap_or_default();
        let route = state.rework_routes.get(&step.id);
        // An exhausted gate has paid for a rejection without authorizing a
        // new attempt. A restart must not buy another review of that draft.
        if progress.iters > 0 && route.is_none() {
            return Err(format!("并行步骤 '{}' 已拒绝且没有剩余返工机会", step.id));
        }
        let Some((index, (_, key, output))) = state
            .completed
            .iter()
            .enumerate()
            .rfind(|(_, (id, _, _))| id == &step.id)
        else {
            continue;
        };
        let verdict = loop_verdict(step, output)?;
        if step
            .loop_abort_on
            .as_ref()
            .is_some_and(|marker| matches_loop_marker(output, verdict, marker))
        {
            return Err(format!("并行步骤 '{}' 已终止工作流", step.id));
        }
        if let Some(route) = route {
            if route.record != index
                || route.policy.as_ref() != state.parallel_policy.as_ref()
                || key != &step.output_key
                || progress.iters == 0
                || progress.total >= saved_limit(wf, state, step, index)
                || matches_loop_marker(output, verdict, cond)
                || rework_target_id(step, output) != route.target
            {
                return Err(format!(
                    "并行步骤 '{}' 的返工记录不匹配，无法安全续跑",
                    step.id
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn add_feedback(pending: &mut HashMap<String, String>, target: &str, feedback: &str) {
    let combined = pending.entry(target.to_owned()).or_default();
    if !combined.is_empty() {
        combined.push_str("\n\n");
    }
    combined.push_str(feedback);
}

// A replacement completed after its rejection already consumed the feedback.
pub(super) fn dag_feedback(wf: &WorkflowDef, state: &CheckpointState) -> HashMap<String, String> {
    let mut feedback = HashMap::new();
    for gate in &wf.steps {
        let Some(route) = state.rework_routes.get(&gate.id) else {
            continue;
        };
        if !state.completed[route.record + 1..]
            .iter()
            .any(|(id, _, _)| id == &route.target)
        {
            add_feedback(
                &mut feedback,
                &route.target,
                &state.completed[route.record].2,
            );
        }
    }
    feedback
}

pub(super) fn records_verdict(wf: &WorkflowDef, step: &WorkflowStepDef) -> bool {
    step.loop_until.is_some() && (!wf.uses_dependency_dag() || repair_dag_shape(wf))
}

pub(super) struct SavedRoute {
    pub record: usize,
    pub target: String,
    pub policy: Option<Vec<u8>>,
    pub gate_targets: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct AssemblyRepair {
    pub(super) target: String,
    pub(super) feedback: String,
    pub(super) used: usize,
    pub(super) policy: Vec<u8>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) files: Vec<RejectedFile>,
}

pub(super) fn loop_policy(wf: &WorkflowDef) -> Vec<u8> {
    // Bind the ordered steps including task templates, tools, contracts and
    // loop routing. Raising a timeout does not change the work being resumed.
    let mut steps = wf.steps.clone();
    for step in &mut steps {
        step.soft_timeout_secs = None;
        step.hard_timeout_secs = None;
    }
    let bytes = serde_json::to_vec(&(wf.staging, wf.max_rounds, steps))
        .expect("serializable workflow steps");
    ring::digest::digest(&ring::digest::SHA256, &bytes)
        .as_ref()
        .to_vec()
}

// A newly reserved mechanical rejection needs its exact repair prompt.
// Once a replacement draft exists, the outline ledger takes over again.
fn uses_saved_route(wf: &WorkflowDef, state: &CheckpointState) -> bool {
    if !state.assembly_repairs.is_empty() {
        return true;
    }
    match wf.name.as_str() {
        // Legacy quiz records did not bind their verdict to a workflow policy.
        "learn_loop" => state
            .rework_routes
            .values()
            .any(|route| route.policy.is_some()),
        "book_outline" => state.rework_routes.get("check").is_some_and(|route| {
            route.policy.is_some() && route.record + 1 == state.completed.len()
        }),
        _ => !state.rework_routes.is_empty(),
    }
}

pub(super) enum ArticleRetry {
    Unrelated,
    Repair,
    Exhausted(String),
}

pub(super) fn article_retry(
    wf: &WorkflowDef,
    state: &CheckpointState,
) -> Result<ArticleRetry, String> {
    if wf.name != crate::code2book::ARTICLE_WORKFLOW
        || state.last_failure.as_ref().and_then(|f| f.step_id.as_deref()) != Some("review")
        || state.rework_routes.contains_key("review")
    {
        return Ok(ArticleRetry::Unrelated);
    }
    let Some((id, key, output)) = state.completed.last() else { return Ok(ArticleRetry::Unrelated) };
    if id != "review" || key.as_deref() != Some("article_review") {
        return Ok(ArticleRetry::Unrelated);
    }
    let gate = wf.steps.iter().find(|step| step.id == *id).ok_or("缺少文章审阅步骤")?;
    if loop_verdict(gate, output)? != Some("REJECT") {
        return Ok(ArticleRetry::Unrelated);
    }
    let progress = state.loop_iters.get(id).ok_or("审阅断点缺少返工计数")?;
    let limit = gate.max_iterations_on_progress.or(gate.max_iterations).unwrap_or(3).min(10);
    if progress.total >= limit {
        return Ok(ArticleRetry::Exhausted(format!(
            "文章已累计拒绝 {} 次，达到返工上限 {limit}，请核对审阅意见后重新起草", progress.total
        )));
    }
    Ok(ArticleRetry::Repair)
}

// A terminal rejection has no automatic jump. An explicit resume may use
// the remaining progress allowance, but only to repair that exact draft.
pub(super) fn resume_article_rejection(
    wf: &WorkflowDef,
    state: &mut CheckpointState,
    topic: &str,
) -> Result<(), String> {
    match article_retry(wf, state)? {
        ArticleRetry::Unrelated => return Ok(()),
        ArticleRetry::Exhausted(reason) => return Err(reason),
        ArticleRetry::Repair => {}
    }
    state.rework_routes.insert("review".into(), SavedRoute {
        record: state.completed.len() - 1,
        target: "write".into(),
        policy: None,
        gate_targets: Vec::new(),
    });
    validate_resume(wf, state, topic)
}

/// Run before copying checkpoints or recovering any external effects.
pub(super) fn validate_resume(
    wf: &WorkflowDef,
    state: &CheckpointState,
    topic: &str,
) -> Result<(), String> {
    if repair_dag_shape(wf) && topic != state.topic {
        return Err("并行返工的任务主题已变化，无法安全续跑".into());
    }
    if !uses_saved_route(wf, state) {
        return Ok(());
    }
    if !state.assembly_repairs.is_empty() {
        let policy = loop_policy(wf);
        for (id, (_, repair)) in &state.assembly_repairs {
            let rule = wf.steps.iter().find(|step| step.id == *id)
                .and_then(|step| step.collect_plan_tasks.as_ref()?.on_fail.as_ref());
            if wf.uses_dependency_dag() || repair.policy != policy || !rule.is_some_and(|rule| {
                (rule.rework == repair.target || rule.global_rework.as_ref() == Some(&repair.target))
                    && (1..=rule.max_attempts.unwrap_or(2).min(5)).contains(&repair.used)
            }) {
                return Err(format!("装配步骤 '{id}' 的返工配置或次数不匹配，无法续跑"));
            }
        }
    }
    let mut policies = state
        .rework_routes
        .values()
        .filter_map(|r| r.policy.as_ref())
        .peekable();
    if policies.peek().is_some() {
        let current = loop_policy(wf);
        if policies.any(|saved| *saved != current) {
            return Err("返工的步骤配置已变化，请恢复原配置或重新启动工作流".into());
        }
    }
    if wf.uses_dependency_dag() {
        return Ok(());
    }
    if topic != state.topic {
        return Err("串行返工的任务主题已变化，请使用原主题续跑或重新启动工作流".into());
    }
    let jump = serial_reservation(wf, state).ok_or("串行返工的裁决或目标已变化，无法安全续跑")?;
    // Even without a digest, never jump over a missing prerequisite. Skipped
    // conditional steps also have a Step record (with an empty result).
    let mut prior = state.completed[..jump.record].iter();
    for step in &wf.steps[..jump.target] {
        if !prior.any(|(id, key, _)| id == &step.id && key == &step.output_key) {
            return Err(format!(
                "串行返工断点缺少前置步骤 '{}' 的匹配记录，无法安全续跑",
                step.id
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct SerialReservation {
    pub record: usize,
    pub target: usize,
    pub gate: usize,
}

impl SerialReservation {
    /// Only reuse a contiguous sequence of replacements under a checked
    /// workflow policy. An older PASS cannot approve a newer input.
    pub(super) fn completed_prefix_end(
        self,
        wf: &WorkflowDef,
        state: &CheckpointState,
        invalidated: &std::collections::HashSet<String>,
    ) -> Option<usize> {
        let gate = &wf.steps[self.gate].id;
        if !state.assembly_repairs.contains_key(gate)
            && !state.rework_routes.get(gate).is_some_and(|route| route.policy.is_some())
        {
            return None;
        }
        let latest: HashMap<_, _> = state.completed.iter().enumerate()
            .skip(self.record + 1)
            .map(|(index, (id, _, _))| (id.as_str(), index))
            .collect();
        let mut previous = self.record;
        for index in self.target..self.gate {
            let step = &wf.steps[index];
            let Some(&record) = latest.get(step.id.as_str()) else { return Some(index) };
            let (_, key, output) = &state.completed[record];
            if record <= previous || key != &step.output_key || invalidated.contains(&step.id) {
                return Some(index);
            }
            if let Some(marker) = &step.loop_until {
                let passed = state.loop_iters.get(&step.id).is_some_and(|p| p.iters == 0)
                    && !state.rework_routes.contains_key(&step.id)
                    && control_text(wf, step, output).is_ok_and(|text| {
                        loop_verdict(step, text).is_ok_and(|verdict| {
                            matches_loop_marker(text, verdict, marker)
                                && !step.loop_abort_on.as_ref().is_some_and(|abort| {
                                    matches_loop_marker(text, verdict, abort)
                                })
                        })
                    });
                if !passed {
                    return Some(index);
                }
            }
            previous = record;
        }
        Some(self.gate)
    }

    pub(super) fn restore_feedback(
        self,
        wf: &WorkflowDef,
        state: &CheckpointState,
        history: &mut HashMap<usize, Vec<String>>,
    ) -> Option<String> {
        // A later review can send execution back through an earlier gate.
        // Restore every open streak, even when assembly owns the latest jump.
        for (index, gate) in wf.steps.iter().enumerate().filter(|(_, s)| s.loop_carry_history) {
            let Some(route) = state.rework_routes.get(&gate.id) else { continue };
            let Some(progress) = state.loop_iters.get(&gate.id) else { continue };
            // The active gate's latest verdict is appended by rework_feedback below.
            let active = usize::from(index == self.gate);
            let count = progress.iters.saturating_sub(active).min(4);
            let mut messages: Vec<_> = state.completed.iter()
                .take(route.record + 1 - active)
                .rev()
                .filter(|(id, _, _)| id == &gate.id)
                .take(count)
                .map(|(_, _, output)| output.clone())
                .collect();
            messages.reverse();
            history.insert(index, messages);
        }
        let step = &wf.steps[self.gate];
        if let Some((_, repair)) = state.assembly_repairs.get(&step.id) {
            return (self.record + 1 == state.completed.len()
                && !state.nested.contains_key(&repair.target))
                .then(|| repair.feedback.clone());
        }
        let message = rework_feedback(step, self.gate, &state.completed[self.record].2, history);
        // An active child already owns its rendered topic, including feedback.
        (self.record + 1 == state.completed.len()
            && !state.nested.contains_key(&wf.steps[self.target].id))
        .then_some(message)
    }
}

// Quiz explanations and supplement requests include verbatim learner text.
// Only the final engine-authored line may choose the next step.
fn control_text<'a>(
    wf: &WorkflowDef,
    step: &WorkflowStepDef,
    output: &'a str,
) -> Result<&'a str, String> {
    if wf.name != "learn_loop" {
        return Ok(output);
    }
    let marker = output.trim_end().lines().last().unwrap_or("").trim();
    match step.id.as_str() {
        "quiz" if matches!(marker, "QUIZ_PASS" | "QUIZ_FAIL") => Ok(marker),
        "supplement" if matches!(marker, "ALL_DONE" | "SUPPLEMENT") => Ok(marker),
        "quiz" | "supplement" => Err(format!("步骤 {} 缺少有效的末行裁决", step.id)),
        _ => Ok(output),
    }
}

// A user can request another repair after the automatic streak stops.
// Keep both counters intact. The next rejection still hits the streak guard
// unless the normal review checks establish progress.
pub(super) fn outline_resume_blocked(
    p: Progress,
    max: usize,
    limit: usize,
    failed: Option<&str>,
    last_completed: Option<&str>,
) -> bool {
    // A rejected draft can fail to produce a replacement (e.g. a missing
    // field). It has not been reviewed again. Resume the pending edit only
    // while the same rejection is still the latest completed step.
    let pending = last_completed == Some("review") && matches!(failed, Some("review" | "draft"));
    p.total >= limit || (p.iters >= max && !pending)
}

pub(super) fn exhausted_review(cwd: &Path, id: &str, wf: &WorkflowDef) -> bool {
    let name = wf.name.as_str();
    if name == crate::code2book::ARTICLE_WORKFLOW {
        return load_checkpoint(cwd, id).is_ok_and(|state| matches!(article_retry(wf, &state), Ok(ArticleRetry::Exhausted(_))));
    }
    if !matches!(name, "book_outline" | "code2book") {
        return false;
    }
    let Ok(mut state) = load_checkpoint(cwd, id) else {
        return false;
    };
    if name == "code2book" {
        let Some(link) = state.nested.get("outline") else {
            return false;
        };
        let Ok(child) = load_checkpoint(cwd, &link.child_wf_id) else {
            return false;
        };
        state = child;
    }
    if state.workflow_name != "book_outline"
        || !matches!(
            state.last_failure.as_ref().and_then(|f| f.step_id.as_deref()),
            Some("review" | "draft")
        )
    {
        return false;
    }
    let Some(p) = state.loop_iters.get("review") else {
        return false;
    };
    let Some((id, _, receipt)) = state.completed.last() else {
        return false;
    };
    let Some((_, _, draft)) = state
        .completed
        .iter()
        .rev()
        .find(|(id, _, _)| id == "draft")
    else {
        return false;
    };
    id == "review"
        && crate::code2book::outline_review_for(draft, receipt)
            .is_some_and(|r| !r.approved() && !r.needs_evidence())
        && p.total >= crate::code2book::review_limit(draft, receipt)
}

fn saved_limit(wf: &WorkflowDef, state: &CheckpointState, step: &WorkflowStepDef, record: usize) -> usize {
    if wf.name != "book_outline" || step.id != "review" { return 10; }
    let Some((_, _, receipt)) = state.completed.get(record) else { return 10 };
    state.completed[..record].iter().rev().find(|(id, _, _)| id == "draft")
        .map_or(10, |(_, _, draft)| crate::code2book::review_limit(draft, receipt))
}

/// Resume the latest outstanding jump.
pub(super) fn serial_reservation(
    wf: &WorkflowDef,
    state: &CheckpointState,
) -> Option<SerialReservation> {
    if !uses_saved_route(wf, state) {
        return None;
    }
    let verdict = state.rework_routes.iter().max_by_key(|(_, r)| r.record);
    if let Some((id, (record, repair))) = state.assembly_repairs.iter().max_by_key(|(_, (r, _))| *r) {
        if verdict.is_none_or(|(_, route)| *record >= route.record) {
            let gate = wf.steps.iter().position(|s| s.id == *id)?;
            let target = wf.steps.iter().position(|s| s.id == repair.target)?;
            return (target < gate).then_some(SerialReservation { record: *record, target, gate });
        }
    }
    let (id, route) = verdict?;
    let record = route.record;
    let target_id = &route.target;
    let gate = wf.steps.iter().position(|s| s.id == *id)?;
    let target = wf.steps.iter().position(|s| s.id == *target_id)?;
    let step = &wf.steps[gate];
    let (saved_id, _, output) = state.completed.get(record)?;
    let output = control_text(wf, step, output).ok()?;
    let verdict = loop_verdict(step, output).ok()?;
    let progress = state.loop_iters.get(id)?;
    if saved_id != id
        || target > gate
        || progress.iters == 0
        || progress.total >= saved_limit(wf, state, step, record)
        || matches_loop_marker(output, verdict, step.loop_until.as_ref()?)
        || rework_target_id(step, output) != target_id
        || step
            .loop_abort_on
            .as_ref()
            .is_some_and(|m| matches_loop_marker(output, verdict, m))
    {
        return None;
    }
    Some(SerialReservation {
        record,
        target,
        gate,
    })
}

impl CheckpointLog {
    pub(super) fn progress(&self, id: &str) -> Progress {
        self.loops.lock().get(id).copied().unwrap_or_default()
    }

    // Only the scheduler writes loop decisions (after joining a DAG wave).
    // Do not schedule more work if its reservation cannot be persisted.
    pub(super) fn save_progress(&self, id: &str, next: Progress) -> Result<(), String> {
        self.save_decision(id, next, None, None)
    }

    fn save_decision(
        &self,
        id: &str,
        next: Progress,
        target: Option<&str>,
        rework_policy: Option<Vec<u8>>,
    ) -> Result<(), String> {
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
                rework_to: target.map(str::to_owned),
                rework_policy,
                gate_targets: Vec::new(),
            },
            true,
        )
        .map_err(|e| format!("无法保存步骤 {id} 的返工进度：{e}"))?;
        self.loops.lock().insert(id.to_owned(), next);
        Ok(())
    }

    fn store_verdict(
        &self,
        step: &WorkflowStepDef,
        output: &str,
        decision: Decision,
    ) -> Result<(), String> {
        let progress = decision.progress;
        let evidence = decision.evidence;
        self.write_result(
            &step.id,
            step.output_key.as_deref(),
            output,
            None,
            Some(decision),
            true,
        )
        .map_err(|error| format!("无法保存步骤 {} 的裁决和返工进度：{error}", step.id))?;
        let mut loops = self.loops.lock();
        loops.insert(step.id.clone(), progress);
        if let Some(reserved) = evidence {
            loops.insert("review_evidence".into(), reserved);
        }
        Ok(())
    }

    // Save even the last request in an exhausted batch. It becomes a
    // reservation only when the user explicitly continues the review.
    pub(super) fn record_evidence_request(
        &self,
        step: &WorkflowStepDef,
        output: &str,
        limit: usize,
    ) -> Result<bool, String> {
        let used = self.progress("review_evidence").iters;
        let available = used < limit;
        let decision = Decision {
            progress: self.progress(&step.id),
            evidence: available.then(|| Progress::evidence(used + 1, limit)),
            target: None,
            policy: None,
            files: Vec::new(),
            gate_targets: Vec::new(),
        };
        self.store_verdict(step, output, decision)?;
        Ok(available)
    }

    pub(super) fn reserve_evidence(
        &self,
        id: &str,
        used: usize,
        limit: usize,
    ) -> Result<(), String> {
        self.save_progress(id, Progress::evidence(used, limit))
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
    after_save: Option<ChatEvent>,
) -> Result<LoopNav, String> {
    loop_decision_with_review(
        wf,
        step,
        last_output,
        ckpt,
        vars,
        review_engine,
        ctx,
        topic,
        after_save,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn loop_decision_with_review(
    wf: &WorkflowDef,
    step: &WorkflowStepDef,
    last_output: &str,
    ckpt: &CheckpointLog,
    vars: &HashMap<String, String>,
    review_engine: &Option<Arc<crate::advisor_monitor::AdvisorReviewEngine>>,
    ctx: &WorkflowRunContext,
    topic: &str,
    mut after_save: Option<ChatEvent>,
    baseline: Option<&crate::code2book::article_repair::ReviewBaseline>,
) -> Result<LoopNav, String> {
    let Some(cond) = &step.loop_until else {
        return Ok(LoopNav::Advance);
    };
    let atomic = records_verdict(wf, step);
    let mut persist = |progress: Progress, target: Option<&str>| -> Result<(), String> {
        if !atomic {
            return ckpt.save_decision(&step.id, progress, target, None);
        }
        let (gate_targets, files) = match step.gate_invalidate.as_ref().zip(target) {
            Some((rule, to)) if rule.rework == to => {
                let targets = vars.get(&gate_targets_key(&step.id)).map_or("", String::as_str);
                let ids: BTreeSet<_> = targets.split(',').filter(|id| !id.is_empty()).collect();
                let files = rejected_files(&ckpt.cwd, &rule.path, vars, ids.iter().copied())?;
                (ids.into_iter().map(str::to_owned).collect(), files)
            }
            _ => (Vec::new(), Vec::new()),
        };
        ckpt.store_verdict(
            step,
            last_output,
            Decision {
                progress,
                evidence: None,
                target: target.map(str::to_owned),
                policy: target.map(|_| loop_policy(wf)),
                files: files.clone(),
                gate_targets,
            },
        )?;
        if let Some(to) = target {
            ckpt.invalidate_reserved(step, to, vars, &files, ctx)?;
        }
        if let Some(event) = after_save.take() {
            let _ = ctx.event_tx.send(event);
        }
        Ok(())
    };
    let previous = ckpt.progress(&step.id);
    let control = control_text(wf, step, last_output)?;
    let verdict = match loop_verdict(step, control) {
        Ok(verdict) => verdict,
        Err(error) => {
            if atomic {
                persist(previous, None)?;
            }
            return Err(error);
        }
    };
    // 显式声明了熔断标记的 step 才有「不可返工」终局；
    // 缺省一律返工（见 `loop_abort_on` 文档）。
    if let Some(marker) = &step.loop_abort_on {
        if matches_loop_marker(control, verdict, marker) {
            if atomic {
                persist(previous, None)?;
            }
            return Err(format!(
                "step '{}' 终止 workflow：{}",
                step.id,
                last_output.chars().take(500).collect::<String>()
            ));
        }
    }
    if matches_loop_marker(control, verdict, cond) {
        persist(previous.passed(), None)?;
        return Ok(LoopNav::Advance);
    }
    let metric_prev = previous.metric;
    let mut fresh_scope = None;
    let metric_now = if wf.name == crate::code2book::ARTICLE_WORKFLOW
        && step.output_key.as_deref() == Some("article_review")
        && step.loop_progress_marker.as_deref() == Some("TARGETS:")
    {
        // Persist the best count across resume. A larger set is progress
        // only if all prior patches replay and every target is new.
        let remaining = crate::code2book::article_repair::remaining_targets(control, vars);
        fresh_scope = remaining.filter(|&count| {
            metric_prev.is_some_and(|best| count >= best)
                && baseline.is_some_and(|b| b.fresh_scope(previous.total, count))
        });
        remaining.map(|count| metric_prev.map_or(count, |best| best.min(count)))
    } else {
        step.loop_progress_marker
            .as_deref()
            .and_then(|m| parse_progress_metric(last_output, m))
    };
    let draft = vars.get("outline_draft")
        .filter(|_| wf.name == "book_outline" && step.id == "review");
    let narrowed = draft.is_some_and(|d| crate::code2book::review_narrowed(d, last_output));
    let mut next = if narrowed { previous.passed() } else { previous }.rejected(metric_now);
    // Correcting an invalid receipt on the same draft is not another
    // failed writer attempt. Keep the cumulative safety ceiling intact.
    if !narrowed && previous.iters > 0 && draft
        .and_then(|d| crate::code2book::outline_review_for(d, last_output))
        .is_some_and(|r| r.replaces_invalid)
    {
        next.iters = previous.iters;
    }
    // Keep the shared total, but a rejected copy edit only spends the
    // selected article's allowance. Never derive ownership from prose.
    let alignment = draft.zip(vars.get("survey"))
        .and_then(|(d, survey)| crate::code2book::alignment_rejection(survey, d, last_output));
    if let Some((_, attempts)) = &alignment {
        next.iters = *attempts;
    }
    // Preserve the rejection and its exact draft before stopping. A human
    // edit never reserves an automatic writer pass, including after replay.
    if alignment.is_some() && topic.split_whitespace().nth(3) == Some("--apply-copy") {
        persist(next, None)?;
        return Err(format!("人工稿未通过，请修改后重新提交。{}", output_excerpt(last_output, 350)));
    }
    let count = next.iters;
    let max = step.max_iterations.unwrap_or(3).min(10);
    let limit = draft.map_or(10, |d| crate::code2book::review_limit(d, last_output));
    // Persist the actual route with its budget charge. Exhaustion and advisor
    // escalation are not reservations, even though they also increment iters.
    let extension = step
        .max_iterations_on_progress
        .zip(metric_now.zip(metric_prev))
        .filter(|(cap, (now, prev))| (now < prev || fresh_scope.is_some()) && count < (*cap).min(10));
    let target = (next.total < limit && (count < max || extension.is_some()))
        .then(|| rework_target_id(step, control));
    persist(next, target)?;
    if next.total >= limit && count < 10 {
        return Err(format!(
            "step '{}' 累计拒绝已达 {limit} 次，停止返工：{}",
            step.id,
            output_excerpt(last_output, 400)
        ));
    }
    if count >= max {
        // Keep the same hard ceiling for shrinking and verified new scopes.
        if let Some((cap, (now, prev))) = extension {
            let cap = cap.min(10);
            let target_id = rework_target_id(step, control);
            let target_idx = wf
                .steps
                .iter()
                .position(|s| s.id == target_id)
                .expect("validate 已保证 loop_back_to/loop_back_routes 指向存在的 step");
            let marker = step.loop_progress_marker.as_deref().unwrap_or("");
            let reason = if let Some(fields) = fresh_scope {
                format!("上轮修订已核验，本轮有 {fields} 个首次出现的待修字段")
            } else {
                format!("「{marker}」{prev} → {now} 仍在收敛")
            };
            let _ = ctx.event_tx.send(ChatEvent::Status {
                message: format!(
                    "↩ 第 {count} 轮返工（已达 max_iterations={max}，但{reason}，放宽到 {cap} 轮）：跳回 '{target_id}' 重做"
                ),
            });
            return Ok(LoopNav::Rework(target_idx));
        }
        // 「不可放行」标记：gate 已给出带证据的硬拒绝
        // （如 VERDICT: REJECT），不许 advisor 复核把
        // 失败吞成成功，直接判死（见 loop_no_release_on）。
        // An advisor cannot override a graded answer or a learner request,
        // including on installations with an older workflow template.
        let hard_stop = match (wf.name.as_str(), step.id.as_str()) {
            ("learn_loop", "quiz") => Some("QUIZ_FAIL"),
            ("learn_loop", "supplement") => Some("SUPPLEMENT"),
            _ => step.loop_no_release_on.as_deref(),
        };
        if let Some(marker) = hard_stop {
            if matches_loop_marker(control, verdict, marker) {
                if let Some((key, _)) = &alignment {
                    return Err(format!("文章 {key} 已退回 {count} 次，达到本篇上限 {max}，全书累计退回 {}/{limit} 次。{}",
                        next.total, last_output.chars().take(200).collect::<String>()));
                }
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
        let target_id = rework_target_id(step, control);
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
    let target_id = rework_target_id(step, control);
    let target_idx = wf
        .steps
        .iter()
        .position(|s| s.id == target_id)
        .expect("validate 已保证 loop_back_to/loop_back_routes 指向存在的 step");
    let round = if wf.name == "book_outline" && step.id == "review" {
        let owner;
        let detail = if let Some((key, _)) = &alignment {
            owner = format!("{key} 本篇退回");
            &owner
        } else if narrowed {
            "已核实修订进展，连续拒绝重新计数"
        } else {
            "连续拒绝"
        };
        format!(
            "第 {} 轮返工（{detail} {count}/{max}，累计拒绝 {}/{limit}）",
            next.total, next.total
        )
    } else {
        format!("第 {count} 轮返工")
    };
    let _ = ctx.event_tx.send(ChatEvent::Status {
        message: format!(
            "↩ {round}，step '{}' 未满足「{cond}」，跳回 '{target_id}' 重做",
            step.id
        ),
    });
    Ok(LoopNav::Rework(target_idx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_review_can_retry_beyond_streak_but_not_cumulative_limit() {
        let p = Progress {
            iters: 3,
            total: 7,
            metric: None,
        };
        let last = Some("review");
        assert!(outline_resume_blocked(p, 3, 10, None, last));
        assert!(outline_resume_blocked(p, 3, 10, Some("check"), last));
        assert!(outline_resume_blocked(p, 3, 10, Some("draft"), Some("draft")));
        let next = p.rejected(None);
        assert_eq!((next.iters, next.total), (4, 8));
        for failure in [Some("review"), Some("draft")] {
            assert!(!outline_resume_blocked(p, 3, 10, failure, last));
            assert!(outline_resume_blocked(next, 3, 8, failure, last));
            assert!(outline_resume_blocked(next.passed(), 3, 8, failure, last));
        }
    }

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
        let second = CheckpointLog::resume_for_test(
            cwd,
            "wf-gate-2",
            &load_checkpoint(cwd, "wf-gate-1").unwrap(),
        );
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
        let third = CheckpointLog::resume_for_test(
            cwd,
            "wf-gate-3",
            &load_checkpoint(cwd, "wf-gate-2").unwrap(),
        );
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
