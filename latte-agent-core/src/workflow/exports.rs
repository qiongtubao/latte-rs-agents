//! Nested exports are parent variables, not public workflow outputs. Save
//! them on the same JSONL line as their primary output so a torn write
//! cannot mark a step complete without the evidence needed downstream.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct StepExports {
    contract: Vec<u8>,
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

    pub(super) fn capture(
        step: &WorkflowStepDef,
        values: Option<&BTreeMap<String, String>>,
    ) -> Option<Self> {
        (!step.export.is_empty()).then(|| Self {
            contract: Self::contract(step),
            skipped: values.is_none(),
            values: values.cloned().unwrap_or_default(),
        })
    }

    fn matches(&self, step: &WorkflowStepDef) -> bool {
        !step.export.is_empty()
            && self.contract == Self::contract(step)
            && if self.skipped {
                self.values.is_empty()
            } else {
                self.values.keys().eq(step.export.keys())
            }
    }
}

impl CheckpointState {
    /// Upgrade only the in-memory state. The successor will save the
    /// recovered values atomically with the parent step's primary result.
    pub fn recover_legacy_exports(
        &mut self,
        cwd: &Path,
        wf: &WorkflowDef,
        topic: &str,
    ) -> Result<(), String> {
        if self.completed_children.is_empty() || wf.steps.iter().all(|s| s.export.is_empty()) {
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
        for (index, (id, output_key, output)) in self.completed.iter().enumerate() {
            if invalid.as_ref().is_some_and(|ids| ids.contains(id)) {
                continue;
            }
            if let Some((binding, step)) = self.completed_children.get(&index).zip(
                wf.steps
                    .iter()
                    .find(|step| step.id == *id && !step.export.is_empty()),
            ) {
                if (!topic.trim().is_empty() && topic != self.topic)
                    || self.workflow_name != wf.name
                    || *output_key != step.output_key
                {
                    return Err(format!("步骤 '{id}' 的父流程输入已变化，无法恢复导出值"));
                }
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
                self.exports.insert(
                    index,
                    StepExports {
                        contract: StepExports::contract(step),
                        skipped: false,
                        values,
                    },
                );
            }
            self.restore_exports(index, &mut vars);
            if let Some(key) = output_key {
                vars.insert(
                    key.clone(),
                    crate::controller::strip_review_annotation(output),
                );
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
        let mut next = 0;
        let mut index = 0;
        self.completed.retain(|(id, key, _)| {
            let retain = keep(id, key);
            if retain {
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
        log.record_step("obsolete", None, "discarded");
        let values = BTreeMap::from([(
            "survey".into(),
            "extent.c:88\n\n---\n⚠️ [监察审查]note".into(),
        )]);
        log.record_result(
            "plan",
            Some("proposal"),
            "summary",
            StepExports::capture(step, Some(&values)),
        );
        let mut state = load_checkpoint(dir.path(), "wf-outer-1").unwrap();
        state.retain_completed(|id, _| id != "obsolete");
        state.validate_exports(&wf).unwrap();
        let mut vars = HashMap::new();
        state.restore_exports(0, &mut vars);
        assert_eq!(vars["survey"], "extent.c:88");
        wf.steps[0].export.insert("survey".into(), "changed".into());
        assert!(state.validate_exports(&wf).is_err());
        wf.steps[0]
            .export
            .insert("survey".into(), "evidence".into());
        let saved = state.exports.get_mut(&0).unwrap();
        saved.values.insert("topic".into(), "unexpected".into());
        assert!(state.validate_exports(&wf).is_err());
        state
            .exports
            .insert(0, StepExports::capture(&wf.steps[0], None).unwrap());
        state.validate_exports(&wf).unwrap();
        vars.clear();
        state.restore_exports(0, &mut vars);
        assert!(vars.is_empty());
    }
}
