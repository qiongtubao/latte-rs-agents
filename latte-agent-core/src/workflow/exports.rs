//! Nested exports are parent variables, not public workflow outputs. Save
//! them on the same JSONL line as their primary output so a torn write
//! cannot mark a step complete without the evidence needed downstream.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct StepExports {
    contract: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result_digest: Option<Vec<u8>>,
    skipped: bool,
    values: BTreeMap<String, String>,
}

impl StepExports {
    fn contract(step: &WorkflowStepDef) -> Vec<u8> {
        let bytes = serde_json::to_vec(&(
            &step.workflow,
            step.task_text(),
            &step.output_from,
            &step.output_key,
            &step.export,
            &step.when_any,
            &step.unless_any,
            format!("{:?}", step.match_scope),
        ))
        .expect("serializable workflow export configuration");
        ring::digest::digest(&ring::digest::SHA256, &bytes)
            .as_ref()
            .to_vec()
    }

    // Bind the primary output and every exported value to the exact task.
    // The configuration hash alone only covers the unrendered template.
    fn digest(&self, step_id: &str, task: &str, output: &str) -> Vec<u8> {
        let bytes = serde_json::to_vec(&(
            step_id,
            &self.contract,
            task,
            output,
            self.skipped,
            &self.values,
        ))
        .expect("serializable nested step result");
        ring::digest::digest(&ring::digest::SHA256, &bytes)
            .as_ref()
            .to_vec()
    }

    pub(super) fn capture(
        wf: &WorkflowDef,
        step: &WorkflowStepDef,
        vars: &HashMap<String, String>,
        output: &str,
        values: Option<&BTreeMap<String, String>>,
    ) -> Option<Self> {
        step.workflow.as_ref()?;
        let mut saved = Self {
            contract: Self::contract(step),
            skipped: values.is_none(),
            values: values.cloned().unwrap_or_default(),
            result_digest: None,
        };
        saved.result_digest = Some(saved.digest(&step.id, &wf.nested_task(step, vars), output));
        Some(saved)
    }

    fn matches(&self, step: &WorkflowStepDef) -> bool {
        step.workflow.is_some()
            && self.contract == Self::contract(step)
            && if self.skipped {
                self.values.is_empty()
            } else {
                self.values.keys().eq(step.export.keys())
            }
    }
}

impl CheckpointState {
    // Checkpoint lines are in completion order. Group them by dependency
    // wave so peers cannot change one another's rendered inputs during replay.
    pub(super) fn completed_waves(&self, wf: &WorkflowDef) -> Result<Vec<Vec<usize>>, String> {
        if !wf.uses_dependency_dag() {
            return Ok((0..self.completed.len()).map(|i| vec![i]).collect());
        }
        let mut records: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, (id, _, _)) in self.completed.iter().enumerate() {
            records.entry(id).or_default().push(index);
        }
        Ok(compute_waves(&wf.steps)?.into_iter().map(|wave| {
            wave.into_iter().flat_map(|idx| {
                records.remove(wf.steps[idx].id.as_str()).unwrap_or_default()
            }).collect()
        }).collect())
    }

    pub(super) fn publish_completed(&self, index: usize, vars: &mut HashMap<String, String>) {
        let (_, key, output) = &self.completed[index];
        if let Some(key) = key {
            vars.insert(key.clone(), crate::controller::strip_review_annotation(output));
        }
        self.restore_exports(index, vars);
    }

    /// Verify completed child results and recover legacy exports in memory.
    /// Only the successor writes the upgraded records.
    pub fn recover_legacy_exports(
        &mut self,
        cwd: &Path,
        wf: &WorkflowDef,
        topic: &str,
    ) -> Result<(), String> {
        if self.exports.is_empty() && wf.steps.iter().all(|s| s.workflow.is_none()) {
            return Ok(());
        }
        let invalid = wf
            .uses_dependency_dag()
            .then(|| dag_invalidated_steps(wf, self));
        let mut vars = HashMap::from([
            ("topic".to_owned(), self.topic.clone()),
            (
                "learn_root".to_owned(),
                crate::learn_doc::learn_root_rel(self.session_id.as_deref()),
            ),
        ]);
        if wf.uses_dependency_dag() {
            for (key, value) in parse_topic_kv(&self.topic) {
                vars.entry(key).or_insert(value);
            }
        }
        for wave in self.completed_waves(wf)? {
            for &index in &wave {
                let (id, output_key, output) = &self.completed[index];
                if invalid.as_ref().is_some_and(|ids| ids.contains(id)) {
                    continue;
                }
                let nested = wf
                    .steps
                    .iter()
                    .find(|step| step.id == *id && step.workflow.is_some());
                if let Some(step) = nested {
                    if (!topic.trim().is_empty() && topic != self.topic)
                        || self.workflow_name != wf.name
                        || *output_key != step.output_key
                    {
                        return Err(format!(
                            "步骤 '{id}' 的父流程输入已变化，无法复用子流程结果"
                        ));
                    }
                    if let Some(saved) = self.exports.get(&index) {
                        if let Some(expected) = &saved.result_digest {
                            let task = wf.nested_task(step, &vars);
                            if saved.digest(id, &task, output) != *expected {
                                return Err(format!(
                                    "步骤 '{id}' 的任务输入或子流程结果已变化，无法复用断点"
                                ));
                            }
                        }
                    }
                }
                if let Some((binding, step)) = self
                    .completed_children
                    .get(&index)
                    .zip(nested.filter(|step| !step.export.is_empty()))
                {
                    let task = wf.nested_task(step, &vars);
                    let name = step
                        .workflow
                        .as_deref()
                        .ok_or_else(|| format!("步骤 '{id}' 缺少子流程"))?;
                    let child = binding.checked_child(cwd, name, &task)?;
                    let primary = match &step.output_from {
                        Some(key) => child.output(key),
                        None => {
                            // Parallel siblings finish in arbitrary order. The
                            // workflow returns its final step in definition order.
                            let definition = nested_definition(cwd, wf.source_dir.as_deref(), name)?;
                            definition.steps.last().and_then(|last| {
                                child
                                    .completed
                                    .iter()
                                    .rev()
                                    .find(|(id, _, _)| id == &last.id)
                                    .map(|(_, _, output)| output.as_str())
                            })
                        }
                    };
                    if child.last_failure.is_some()
                        || child.session_id != self.session_id
                        || child.started_at < self.started_at
                        || child.artifact_paths != self.artifact_paths
                        || primary != Some(output.as_str())
                    {
                        return Err(format!(
                            "步骤 '{id}' 的子流程断点与父流程记录不一致，无法恢复导出值"
                        ));
                    }
                    let mut values = BTreeMap::new();
                    for (var, key) in &step.export {
                        let value = child
                            .output(key)
                            .ok_or_else(|| format!("步骤 '{id}' 的子流程断点缺少导出项 '{key}'"))?;
                        values.insert(var.clone(), value.to_owned());
                    }
                    let saved = StepExports::capture(wf, step, &vars, output, Some(&values))
                        .expect("nested step");
                    self.exports.insert(index, saved);
                }
            }
            for index in wave {
                if !invalid.as_ref().is_some_and(|ids| ids.contains(&self.completed[index].0)) {
                    self.publish_completed(index, &mut vars);
                }
            }
        }
        self.completed_children.clear();
        Ok(())
    }

    pub(super) fn validate_exports(&self, wf: &WorkflowDef) -> Result<(), String> {
        if self.exports.is_empty() && wf.steps.iter().all(|step| step.export.is_empty()) {
            return Ok(());
        }
        let invalid = wf
            .uses_dependency_dag()
            .then(|| dag_invalidated_steps(wf, self));
        for (index, (id, _, _)) in self.completed.iter().enumerate() {
            if invalid.as_ref().is_some_and(|ids| ids.contains(id)) {
                continue;
            }
            let Some(step) = wf.steps.iter().find(|step| step.id == *id) else {
                continue;
            };
            match self.exports.get(&index) {
                Some(saved) if saved.matches(step) => {}
                None if step.export.is_empty() => {}
                _ => {
                    return Err(format!(
                        "步骤 '{id}' 的导出配置已变化或断点缺少导出值，无法恢复下游输入"
                    ))
                }
            }
        }
        Ok(())
    }

    pub(super) fn restore_exports(&self, index: usize, vars: &mut HashMap<String, String>) {
        if let Some(saved) = self.exports.get(&index) {
            for (key, value) in &saved.values {
                vars.insert(
                    key.clone(),
                    crate::controller::strip_review_annotation(value),
                );
            }
        }
    }

    // DAG recovery can invalidate a branch while keeping a later sibling.
    // Keep exports paired with the exact occurrence that produced them.
    pub(super) fn retain_completed(&mut self, keep: impl Fn(&str, &Option<String>) -> bool) {
        let mut previous = std::mem::take(&mut self.exports);
        let mut routes = std::mem::take(&mut self.rework_routes);
        let mut next = 0;
        let mut index = 0;
        self.completed.retain(|(id, key, _)| {
            let retain = keep(id, key);
            if retain {
                if routes.get(id).is_some_and(|route| route.record == index) {
                    let mut route = routes.remove(id).unwrap();
                    route.record = next;
                    self.rework_routes.insert(id.clone(), route);
                }
                if let Some(saved) = previous.remove(&index) {
                    self.exports.insert(next, saved);
                }
                next += 1;
            }
            index += 1;
            retain
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_dag_digest_uses_only_preceding_waves_even_if_peer_finished_first() {
        let dir = tempfile::tempdir().unwrap();
        let wf: WorkflowDef = toml::from_str(r#"
name = "outer"
[[steps]]
id = "peer"
role = "worker"
task = "scan"
output_key = "source"
[[steps]]
id = "child"
workflow = "inner"
task = "process {{source}}"
output_key = "result"
[[steps]]
id = "join"
role = "worker"
task = "{{source}} {{result}}"
depends_on = ["peer", "child"]
"#).unwrap();
        let id = "wf-outer-1";
        let log = CheckpointLog::new(dir.path(), id, "outer", "source=initial", [], None);
        log.record_step("peer", Some("source"), "later").unwrap();
        let vars = HashMap::from([("source".into(), "initial".into())]);
        log.record_result(
            "child", Some("result"), "done",
            StepExports::capture(&wf, &wf.steps[1], &vars, "done", Some(&BTreeMap::new())),
        ).unwrap();
        let mut state = load_checkpoint(dir.path(), id).unwrap();
        state.recover_legacy_exports(dir.path(), &wf, "").unwrap();
    }

    #[test]
    fn primary_only_nested_result_is_bound_to_rendered_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let wf: WorkflowDef = toml::from_str(
            r#"
name = "outer"
[[steps]]
id = "scan"
role = "worker"
task = "read"
output_key = "source"
[[steps]]
id = "plan"
workflow = "inner"
task = "{{source}} / {{topic}} / {{source}} / {{unknown}}"
output_key = "proposal"
"#,
        )
        .unwrap();
        let step = &wf.steps[1];
        let vars = HashMap::from([
            ("source".into(), "raw {{topic}}".into()),
            ("topic".into(), "project".into()),
        ]);
        assert_eq!(
            wf.nested_task(step, &vars),
            "raw {{topic}} / project / raw {{topic}} / {{unknown}}"
        );
        let id = "wf-outer-1";
        let log = CheckpointLog::new(dir.path(), id, "outer", "project", [], None);
        log.record_step("scan", Some("source"), &vars["source"]).unwrap();
        log.record_result(
            "plan",
            Some("proposal"),
            "summary",
            StepExports::capture(&wf, step, &vars, "summary", Some(&BTreeMap::new())),
        ).unwrap();
        let mut state = load_checkpoint(dir.path(), id).unwrap();
        state.validate_exports(&wf).unwrap();
        state.recover_legacy_exports(dir.path(), &wf, "").unwrap();
        assert!(state
            .recover_legacy_exports(dir.path(), &wf, "different")
            .is_err());
        for index in [0, 1] {
            let mut changed = load_checkpoint(dir.path(), id).unwrap();
            changed.completed[index].2.push_str(" changed");
            assert!(changed.recover_legacy_exports(dir.path(), &wf, "").is_err());
        }
    }

    #[test]
    fn only_declared_exports_survive_branch_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let mut wf: WorkflowDef = toml::from_str(
            r#"
name = "outer"
[[steps]]
id = "plan"
workflow = "inner"
output_key = "proposal"
export = { survey = "evidence" }
"#,
        )
        .unwrap();
        let step = &wf.steps[0];
        let log = CheckpointLog::new(dir.path(), "wf-outer-1", "outer", "", [], None);
        log.record_step("obsolete", None, "discarded").unwrap();
        let values = BTreeMap::from([(
            "survey".into(),
            "extent.c:88\n\n---\n⚠️ [监察审查]note".into(),
        )]);
        log.record_result(
            "plan",
            Some("proposal"),
            "summary",
            StepExports::capture(&wf, step, &HashMap::new(), "summary", Some(&values)),
        ).unwrap();
        let mut state = load_checkpoint(dir.path(), "wf-outer-1").unwrap();
        state.retain_completed(|id, _| id != "obsolete");
        state.validate_exports(&wf).unwrap();
        let mut vars = HashMap::new();
        state.restore_exports(0, &mut vars);
        assert_eq!(vars["survey"], "extent.c:88");
        state.recover_legacy_exports(dir.path(), &wf, "").unwrap();
        state
            .exports
            .get_mut(&0)
            .unwrap()
            .values
            .insert("survey".into(), "wrong.c:1".into());
        assert!(state.recover_legacy_exports(dir.path(), &wf, "").is_err());
        state
            .exports
            .get_mut(&0)
            .unwrap()
            .values
            .clone_from(&values);
        wf.steps[0].export.insert("survey".into(), "changed".into());
        assert!(state.validate_exports(&wf).is_err());
        wf.steps[0]
            .export
            .insert("survey".into(), "evidence".into());
        let saved = state.exports.get_mut(&0).unwrap();
        saved.values.insert("topic".into(), "unexpected".into());
        assert!(state.validate_exports(&wf).is_err());
        state.exports.insert(
            0,
            StepExports::capture(&wf, &wf.steps[0], &HashMap::new(), "", None).unwrap(),
        );
        state.validate_exports(&wf).unwrap();
        vars.clear();
        state.restore_exports(0, &mut vars);
        assert!(vars.is_empty());
    }
}
