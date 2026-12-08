//! Discussion workflow: defines the structure of a multi-agent discussion.
//!
//! Mirrors gsd-core's workflow .md files pattern: a workflow is a sequence of
//! steps, each specifying which agents speak and with what prompt.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::OrchResult;

/// A complete discussion workflow: a sequence of steps with hooks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscussionWorkflow {
    /// Workflow name (e.g. "code_review", "requirements_review").
    pub name: String,
    /// Human-readable description.
    #[serde(default)]
    pub description: String,
    /// Sequence of steps.
    pub steps: Vec<WorkflowStep>,
    /// Maximum discussion rounds.
    #[serde(default = "default_max_rounds")]
    pub max_rounds: usize,
    /// Token budget for shared context (0 = unlimited).
    #[serde(default)]
    pub context_token_budget: usize,
}

fn default_max_rounds() -> usize {
    3
}

impl Default for DiscussionWorkflow {
    fn default() -> Self {
        Self {
            name: "default".into(),
            description: String::new(),
            steps: Vec::new(),
            max_rounds: 3,
            context_token_budget: 0,
        }
    }
}

/// A single step within a discussion workflow.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowStep {
    /// Step identifier (e.g. "present", "review", "decide").
    pub id: String,
    /// Human-readable description.
    #[serde(default)]
    pub description: String,
    /// Agents that speak in this step, in order.
    pub speakers: Vec<String>,
    /// Prompt template for this step. Supports `{{variable}}` substitution.
    pub prompt: String,
    /// Hooks to inject before/after this step.
    #[serde(default)]
    pub hooks: Vec<StepHook>,
    /// If set, the combined output of this step is stored under this key
    /// for use in subsequent steps.
    #[serde(default)]
    pub output_key: Option<String>,
    /// Optional file contract for wave dependency analysis. `input`
    /// declares a file this step reads (making it dependent on the
    /// step that produces it); `output` declares a file this step
    /// produces (making subsequent steps dependent on it).
    #[serde(default)]
    pub contract: Option<FileContract>,
}

/// File-based contract between workflow steps for dependency tracking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileContract {
    /// File path this step consumes as input.
    #[serde(default)]
    pub input: Option<String>,
    /// File path this step produces as output.
    #[serde(default)]
    pub output: Option<String>,
}

/// A hook that runs before or after a workflow step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepHook {
    /// Hook kind.
    pub kind: HookKind,
    /// Agent source for content injection (only for Contribution).
    #[serde(default)]
    pub source: Option<String>,
    /// Template for the hook content.
    #[serde(default)]
    pub template: Option<String>,
    /// Message for gating hooks (shown when check fails).
    #[serde(default)]
    pub message: Option<String>,
}

/// Types of step hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookKind {
    /// Inject content before the step begins.
    Contribution,
    /// Blocking validation check (must pass to proceed).
    Gate,
}

impl DiscussionWorkflow {
    /// Load a workflow from a TOML string.
    pub fn parse(toml_str: &str) -> Result<Self, crate::error::OrchError> {
        toml::from_str(toml_str)
            .map_err(|e| crate::error::OrchError::Config(format!("invalid workflow TOML: {}", e)))
    }

    /// Validate the workflow: check that all referenced agents exist.
    pub fn validate(&self, available_agents: &[String]) -> Result<(), crate::error::OrchError> {
        for step in &self.steps {
            for speaker in &step.speakers {
                if !available_agents.contains(speaker) {
                    return Err(crate::error::OrchError::AgentNotFound(
                        speaker.clone(),
                        available_agents.to_vec(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Build the prompt for a step by substituting variables.
    pub fn build_step_prompt(
        &self,
        step: &WorkflowStep,
        vars: &std::collections::HashMap<String, String>,
    ) -> String {
        let mut prompt = step.prompt.clone();
        for (key, value) in vars {
            prompt = prompt.replace(&format!("{{{{{}}}}}", key), value);
        }
        prompt
    }
}

/// A collection of discussion workflows loaded from one source.
///
/// Source layout supported by [`WorkflowRegistry::load`]:
///   * **Single file** — one named workflow or a legacy `discussion.toml`
///     with `[default_workflow]` and `[workflows.<id>]` sections.
///   * **Directory** — one `*.toml` file per workflow, keyed by its `name` field.
#[derive(Debug, Clone, Default)]
pub struct WorkflowRegistry {
    /// Optional default workflow (used when caller asks for "default").
    pub default: Option<DiscussionWorkflow>,
    /// Named workflows keyed by their `name` field.
    pub workflows: std::collections::HashMap<String, DiscussionWorkflow>,
    /// Named files that require the core execution engine.
    core_workflows: std::collections::HashMap<String, PathBuf>,
    /// Files skipped by the discussion engine and their diagnostics.
    pub skipped: Vec<(String, String)>,
}

impl WorkflowRegistry {
    pub fn core_workflow_path(&self, name: &str) -> Option<&Path> {
        self.core_workflows.get(name).map(PathBuf::as_path)
    }

    /// Load a registry from a path. Detects whether `path` is a file or
    /// directory and dispatches accordingly.
    pub fn load(path: &str) -> OrchResult<Self> {
        let meta = std::fs::metadata(path).map_err(|e| {
            crate::error::OrchError::Config(format!("cannot stat workflow path '{}': {}", path, e))
        })?;

        if meta.is_dir() {
            Self::load_dir(path)
        } else {
            Self::load_file(path)
        }
    }
    /// Load project + global workflow registries and merge them.
    ///
    /// Both layers use the same layout via [`ConfigLayer`]:
    /// - Project: `ConfigLayer::Project.workflows_dir()` (`./.latte/workflows/`)
    /// - Global:  `ConfigLayer::Global.workflows_dir()` (`$LATTE_HOME/workflows.d/` or `~/.latte/workflows.d/`)
    ///
    /// On id collision, **project-wins**: the project's workflow
    /// replaces the global one. The `default` slot is set from
    /// whichever layer has a `default.toml` / `name = "default"`
    /// workflow — if both do, the project's wins. When neither is
    /// present, returns an empty registry.
    ///
    /// `project_path` — optional override for the project workflows dir.
    /// When `None`, defaults to [`ConfigLayer::Project.workflows_dir()`].
    pub fn load_with_global(project_path: Option<&str>) -> OrchResult<Self> {
        let mut merged = Self::default();

        // 1) Project layer: use explicit path or fallback to ConfigLayer.
        let project_dir: Option<String> = project_path
            .filter(|p| std::fs::metadata(p).is_ok())
            .map(|s| s.to_string())
            .or_else(|| {
                latte_agent_core::config::ConfigLayer::Project
                    .workflows_dir()
                    .filter(|d| d.is_dir())
                    .and_then(|d| d.to_str().map(|s| s.to_string()))
            });
        if let Some(path) = project_dir {
            match Self::load(&path) {
                Ok(part) => merged = part,
                // 目录级失败（读不了目录 / 单文件格式坏了）也要留痕，
                // 不能像原来那样 `if let Ok` 直接丢。
                Err(e) => merged
                    .skipped
                    .push((path.clone(), format!("整层加载失败: {e}"))),
            }
        }

        // 2) Global layer: always uses ConfigLayer::Global.
        if let Some(wf_dir) = latte_agent_core::config::ConfigLayer::Global.workflows_dir() {
            if wf_dir.is_dir() {
                let as_str = wf_dir.to_string_lossy().into_owned();
                match Self::load(&as_str) {
                    Ok(global_part) => {
                        if merged.default.is_none()
                            && !merged.core_workflows.contains_key("default")
                        {
                            merged.default = global_part.default;
                        }
                        merged.skipped.extend(global_part.skipped);
                        for (id, wf) in global_part.workflows {
                            if !merged.core_workflows.contains_key(&id) {
                                merged.workflows.entry(id).or_insert(wf);
                            }
                        }
                        for (id, path) in global_part.core_workflows {
                            if !merged.workflows.contains_key(&id)
                                && !(id == "default" && merged.default.is_some())
                            {
                                merged.core_workflows.entry(id).or_insert(path);
                            }
                        }
                    }
                    Err(e) => merged.skipped.push((as_str, format!("整层加载失败: {e}"))),
                }
            }
        }

        Ok(merged)
    }
    /// Register each `*.toml` in `dir` with its corresponding engine.
    fn load_dir(dir: &str) -> OrchResult<Self> {
        let mut entries: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
            .map_err(|e| {
                crate::error::OrchError::Config(format!("cannot read dir '{}': {}", dir, e))
            })?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("toml"))
            .collect();
        entries.sort();

        let mut registry = Self::default();
        for entry in &entries {
            let fname = entry
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry.display().to_string());
            let content = match std::fs::read_to_string(entry) {
                Ok(c) => c,
                Err(e) => {
                    registry.skipped.push((fname, format!("读不出来: {e}")));
                    continue;
                }
            };
            registry.insert_named(entry, fname, &content);
        }
        Ok(registry)
    }

    fn insert_named(&mut self, path: &Path, filename: String, content: &str) {
        let discussion = DiscussionWorkflow::parse(content);
        let id = match &discussion {
            Ok(workflow) => workflow.name.clone(),
            Err(error) => {
                let name = toml::from_str::<toml::Table>(content)
                    .ok()
                    .and_then(|table| {
                        table.get("steps")?.as_array()?;
                        Some(table.get("name")?.as_str()?.to_owned())
                    });
                let Some(name) = name else {
                    self.skipped.push((filename, format!("解析失败: {error}")));
                    return;
                };
                name
            }
        };
        if self.workflows.contains_key(&id) || self.core_workflows.contains_key(&id) {
            self.skipped.push((
                filename,
                format!("workflow 名 '{id}' 与前一个文件重复，已保留先加载的那个"),
            ));
            return;
        }
        let is_default = id == "default" || path.file_stem().is_some_and(|stem| stem == "default");
        match discussion {
            Ok(workflow) => {
                if is_default && !self.core_workflows.contains_key("default") {
                    self.default = Some(workflow.clone());
                }
                self.workflows.insert(id, workflow);
            }
            Err(error) => {
                if is_default && self.default.is_none() {
                    self.core_workflows
                        .insert("default".into(), path.to_path_buf());
                }
                self.core_workflows.insert(id, path.to_path_buf());
                self.skipped.push((
                    filename,
                    format!("step 式 workflow，请用 latte-agent workflow 执行：{error}"),
                ));
            }
        }
    }

    /// Load the legacy single-file format (`discussion.toml`) with
    /// `[default_workflow]` and `[workflows.<id>]` sections.
    fn load_file(path: &str) -> OrchResult<Self> {
        let content = std::fs::read_to_string(path)?;
        let table = toml::from_str::<toml::Table>(&content)
            .map_err(|e| crate::error::OrchError::Config(format!("invalid workflow TOML: {e}")))?;
        if table.contains_key("steps") && table.contains_key("name") {
            let path = Path::new(path);
            let filename = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned();
            let mut registry = Self::default();
            registry.insert_named(path, filename, &content);
            return Ok(registry);
        }

        #[derive(serde::Deserialize, Default)]
        #[serde(default)]
        struct WorkflowsFile {
            default_workflow: Option<DiscussionWorkflow>,
            workflows: std::collections::HashMap<String, DiscussionWorkflow>,
        }

        let wf_file: WorkflowsFile = table.try_into().map_err(|e| {
            crate::error::OrchError::Config(format!("invalid workflow TOML: {}", e))
        })?;
        Ok(Self {
            default: wf_file.default_workflow,
            workflows: wf_file.workflows,
            ..Self::default()
        })
    }

    /// Resolve a workflow by name. Returns the named workflow if present,
    /// otherwise the default. Errors if neither is available.
    pub fn resolve(&self, name: Option<&str>) -> OrchResult<DiscussionWorkflow> {
        if self.core_workflow_path(name.unwrap_or("default")).is_some() {
            return Err(crate::error::OrchError::Config(format!(
                "workflow '{}' requires the core engine; use latte-agent workflow --workflow {} --topic <TOPIC>",
                name.unwrap_or("default"),
                name.unwrap_or("default")
            )));
        }
        if let Some(n) = name {
            if let Some(wf) = self.workflows.get(n) {
                return Ok(wf.clone());
            }
            if n == "default" {
                return self.default.clone().ok_or_else(|| {
                    crate::error::OrchError::Config("no default workflow available".into())
                });
            }
            return Err(crate::error::OrchError::Config(format!(
                "workflow '{}' not found. Available: {:?}",
                n,
                self.workflows.keys().collect::<Vec<_>>()
            )));
        }
        self.default.clone().ok_or_else(|| {
            crate::error::OrchError::Config(
                "no workflow specified and no default configured".into(),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_registry_routes_shipped_gate_definitions_to_core() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../config/workflows");
        let registry = WorkflowRegistry::load(dir.to_str().unwrap()).unwrap();
        for name in [
            "build_verify",
            "implementation_plan",
            "tdd_development",
            "unit_test",
            "code_review",
            "design_and_plan",
            "learn",
            "learn_plan",
            "outline_split",
            "task_refine",
        ] {
            let path = registry.core_workflow_path(name).expect(name);
            latte_agent_core::workflow::load_workflow_file(path).expect(name);
            assert!(registry.resolve(Some(name)).is_err(), "{name}");
        }
        assert!(registry.resolve(Some("tech_director_dispatch")).is_ok());
        let file = dir.join("tdd_development.toml");
        let single = WorkflowRegistry::load(file.to_str().unwrap()).unwrap();
        assert_eq!(
            single.core_workflow_path("tdd_development"),
            Some(file.as_path())
        );
    }

    #[test]
    fn test_parse_workflow() {
        let toml = r#"
name = "code_review"
description = "Multi-perspective code review"
max_rounds = 1

[[steps]]
id = "explain"
speakers = ["programmer"]
prompt = "Explain the changes at {{code_path}}"

[[steps]]
id = "review"
speakers = ["reviewer", "tester"]
prompt = "Review the changes described above."
"#;

        let wf = DiscussionWorkflow::parse(toml).unwrap();
        assert_eq!(wf.name, "code_review");
        assert_eq!(wf.steps.len(), 2);
        assert_eq!(wf.steps[0].speakers, vec!["programmer"]);
        assert_eq!(wf.steps[1].speakers, vec!["reviewer", "tester"]);
    }

    #[test]
    fn test_validate_missing_agent() {
        let wf = DiscussionWorkflow {
            name: "test".into(),
            steps: vec![WorkflowStep {
                id: "s1".into(),
                description: String::new(),
                speakers: vec!["missing_agent".into()],
                prompt: "test".into(),
                hooks: vec![],
                output_key: None,
                contract: None,
            }],
            ..Default::default()
        };

        let err = wf.validate(&["pm".into(), "dev".into()]).unwrap_err();
        assert!(matches!(err, crate::error::OrchError::AgentNotFound(_, _)));
    }

    #[test]
    fn test_build_step_prompt() {
        let wf = DiscussionWorkflow::default();
        let step = WorkflowStep {
            id: "s1".into(),
            description: String::new(),
            speakers: vec!["pm".into()],
            prompt: "Topic: {{topic}}, Sprint: {{sprint}}".into(),
            hooks: vec![],
            output_key: None,
            contract: None,
        };

        let mut vars = std::collections::HashMap::new();
        vars.insert("topic".into(), "Auth".into());
        vars.insert("sprint".into(), "S3".into());

        let prompt = wf.build_step_prompt(&step, &vars);
        assert_eq!(prompt, "Topic: Auth, Sprint: S3");
    }

    #[test]
    fn test_registry_load_dir() {
        let tmp = std::env::temp_dir().join("latte_wf_registry_dir");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        std::fs::write(
            tmp.join("code_review.toml"),
            r#"
name = "code_review"
description = "Multi-perspective review"

[[steps]]
id = "explain"
speakers = ["programmer"]
prompt = "Explain."
"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("bug_triage.toml"),
            r#"
name = "bug_triage"
description = "Triage"

[[steps]]
id = "describe"
speakers = ["tester"]
prompt = "Describe."
"#,
        )
        .unwrap();
        std::fs::write(tmp.join("README.md"), "ignored").unwrap();

        let reg = WorkflowRegistry::load(tmp.to_str().unwrap()).unwrap();
        assert_eq!(reg.workflows.len(), 2);
        assert!(reg.workflows.contains_key("code_review"));
        assert!(reg.workflows.contains_key("bug_triage"));

        let wf = reg.resolve(Some("code_review")).unwrap();
        assert_eq!(wf.name, "code_review");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_registry_load_legacy_file() {
        let tmp = std::env::temp_dir().join("latte_wf_registry_file.toml");
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(
            &tmp,
            r#"
[default_workflow]
name = "std"
description = "Standard"
max_rounds = 2

[[default_workflow.steps]]
id = "s1"
speakers = ["pm"]
prompt = "Hi"

[workflows.code_review]
name = "code_review"
description = "Review"
max_rounds = 1

[[workflows.code_review.steps]]
id = "s1"
speakers = ["reviewer"]
prompt = "Review."
"#,
        )
        .unwrap();

        let reg = WorkflowRegistry::load(tmp.to_str().unwrap()).unwrap();
        assert_eq!(reg.workflows.len(), 1);
        assert!(reg.default.is_some());
        assert_eq!(reg.default.as_ref().unwrap().name, "std");

        let named = reg.resolve(Some("code_review")).unwrap();
        assert_eq!(named.name, "code_review");
        let default = reg.resolve(Some("default")).unwrap();
        assert_eq!(default.name, "std");

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_registry_resolve_missing() {
        let reg = WorkflowRegistry::default();
        let err = reg.resolve(Some("nope")).unwrap_err();
        assert!(format!("{}", err).contains("not found"));
    }

    /// 重名不再让整个目录 `Err`（契约变更，原
    /// `test_registry_dir_duplicate_workflow`）。
    ///
    /// 理由见 [`WorkflowRegistry::skipped`]：目录级硬失败会被
    /// `load_with_global` 的 `if let Ok(..)` 吞掉，结果一个配置小错就让整层
    /// workflow 消失。现在保留先加载的那个、把后来者记进 `skipped`。
    /// 「保留哪一个 + 原因留痕」由 `duplicate_name_skips_the_later_file_only`
    /// 覆盖，这里只锁住「不 Err」这一条。
    #[test]
    fn test_registry_dir_duplicate_workflow() {
        let tmp = std::env::temp_dir().join("latte_wf_registry_dup");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let body = r#"
name = "same"

[[steps]]
id = "s1"
speakers = ["pm"]
prompt = "Hi"
"#;
        std::fs::write(tmp.join("a.toml"), body).unwrap();
        std::fs::write(tmp.join("b.toml"), body).unwrap();

        let reg =
            WorkflowRegistry::load(tmp.to_str().unwrap()).expect("重名不能让整个目录加载失败");
        assert!(reg.workflows.contains_key("same"));
        assert_eq!(reg.workflows.len(), 1);
        assert!(
            reg.skipped
                .iter()
                .any(|(f, r)| f == "b.toml" && r.contains("重复")),
            "后来者要记进 skipped: {:?}",
            reg.skipped
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ── load_with_global ────────────────────────────────────────────────

    /// Helper: redirect `LATTE_HOME` to a temp dir for the duration of a
    /// test, restoring the previous value afterwards. Takes a global
    /// mutex so concurrent test threads don't clobber each other's
    /// `LATTE_HOME` (env vars are process-wide, but cargo test runs
    /// each `#[test]` on a separate thread).
    fn with_latte_home<F: FnOnce(&std::path::Path)>(f: F) {
        use std::sync::Mutex;
        static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
        let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();

        let tmp = std::env::temp_dir().join(format!(
            "latte_wf_test_home_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let prev = std::env::var("LATTE_HOME").ok();
        std::env::set_var("LATTE_HOME", &tmp);
        f(&tmp);
        match prev {
            Some(v) => std::env::set_var("LATTE_HOME", v),
            None => std::env::remove_var("LATTE_HOME"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_load_with_global_only_project() {
        // No global layer; project workflows only.
        let tmp = std::env::temp_dir().join("latte_wf_lwg_project_only");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join("code_review.toml"),
            r#"
name = "code_review"
description = "Project"
[[steps]]
id = "s1"
speakers = ["reviewer"]
prompt = "Review"
"#,
        )
        .unwrap();
        with_latte_home(|_home| {
            let reg = WorkflowRegistry::load_with_global(Some(tmp.to_str().unwrap())).unwrap();
            assert_eq!(reg.workflows.len(), 1);
            assert!(reg.workflows.contains_key("code_review"));
            assert_eq!(reg.workflows["code_review"].description, "Project");
        });
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 一个不属于本 schema 的文件**不能**清空整层。
    ///
    /// 回归的真实故障：`~/.latte/workflows.d/` 22 个文件里 10 个是 core 的
    /// step 式（`role` + `output_key`），字母序第一的 `annotate_code.toml`
    /// 让 `load_dir` 直接 `Err`，而 `load_with_global` 用 `if let Ok(..)` 接，
    /// 于是 12 个本来能用的 workflow 全部消失，用户只看到 `Available: []`。
    #[test]
    fn foreign_schema_file_does_not_wipe_the_whole_layer() {
        let tmp = std::env::temp_dir().join("latte_wf_mixed_schema");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        // 字母序第一，且是 step 式（core 格式）—— 原来它会让整层作废。
        std::fs::write(
            tmp.join("aaa_step_style.toml"),
            r#"
name = "aaa_step_style"
[[steps]]
id = "survey"
role = "programmer"
output_key = "exploration"
task = "看代码"
"#,
        )
        .unwrap();
        // 本 schema 的正常文件，必须还在。
        std::fs::write(
            tmp.join("zzz_ok.toml"),
            r#"
name = "zzz_ok"
description = "Speakers style"
[[steps]]
id = "s1"
speakers = ["reviewer"]
prompt = "Review"
"#,
        )
        .unwrap();

        let reg = WorkflowRegistry::load(tmp.to_str().unwrap()).expect("目录级不该失败");
        assert!(
            reg.workflows.contains_key("zzz_ok"),
            "坏文件之后的正常 workflow 必须照常加载: {:?}",
            reg.workflows.keys().collect::<Vec<_>>()
        );
        assert_eq!(reg.workflows.len(), 1);
        // 跳过原因要指明「格式不匹配」，而不是含糊的 invalid TOML——
        // 后者会让人去改一个本来没问题的文件。
        let (file, reason) = reg
            .skipped
            .iter()
            .find(|(f, _)| f == "aaa_step_style.toml")
            .expect("被跳过的文件必须留痕");
        assert_eq!(file, "aaa_step_style.toml");
        assert!(
            reason.contains("step 式"),
            "原因要说清是格式不匹配: {reason}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 重名也只跳过后来者，不清空整层。
    #[test]
    fn duplicate_name_skips_the_later_file_only() {
        let tmp = std::env::temp_dir().join("latte_wf_dup_name");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let body = |desc: &str| {
            format!(
                r#"
name = "dup"
description = "{desc}"
[[steps]]
id = "s1"
speakers = ["reviewer"]
prompt = "Review"
"#
            )
        };
        std::fs::write(tmp.join("a_first.toml"), body("first")).unwrap();
        std::fs::write(tmp.join("b_second.toml"), body("second")).unwrap();

        let reg = WorkflowRegistry::load(tmp.to_str().unwrap()).expect("重名不该让目录失败");
        assert_eq!(reg.workflows.len(), 1);
        assert_eq!(
            reg.workflows["dup"].description, "first",
            "保留字母序在前的那个"
        );
        assert!(
            reg.skipped
                .iter()
                .any(|(f, r)| f == "b_second.toml" && r.contains("重复")),
            "重名要留痕: {:?}",
            reg.skipped
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_load_with_global_fills_missing() {
        // Project has `code_review`; global has `bug_triage`. Both end
        // up in the registry, project-wins on collision.
        let project = std::env::temp_dir().join("latte_wf_lwg_fill");
        let _ = std::fs::remove_dir_all(&project);
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("code_review.toml"),
            r#"
name = "code_review"
description = "From_project"
[[steps]]
id = "s1"
speakers = ["reviewer"]
prompt = "Review"
"#,
        )
        .unwrap();
        with_latte_home(|home| {
            let wf_dir = home.join("workflows.d");
            std::fs::create_dir_all(&wf_dir).unwrap();
            std::fs::write(
                wf_dir.join("bug_triage.toml"),
                r#"
name = "bug_triage"
description = "From_global"
[[steps]]
id = "s1"
speakers = ["tester"]
prompt = "Triage"
"#,
            )
            .unwrap();
            let reg = WorkflowRegistry::load_with_global(Some(project.to_str().unwrap())).unwrap();
            assert_eq!(reg.workflows.len(), 2);
            assert!(reg.workflows.contains_key("code_review"));
            assert!(reg.workflows.contains_key("bug_triage"));
            assert_eq!(reg.workflows["code_review"].description, "From_project");
            assert_eq!(reg.workflows["bug_triage"].description, "From_global");
        });
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn test_load_with_global_only_global() {
        // No project path; global layer supplies everything.
        with_latte_home(|home| {
            let wf_dir = home.join("workflows.d");
            std::fs::create_dir_all(&wf_dir).unwrap();
            std::fs::write(
                wf_dir.join("default.toml"),
                r#"
name = "default"
description = "From_global_only"
[[steps]]
id = "s1"
speakers = ["pm"]
prompt = "Hi"
"#,
            )
            .unwrap();
            let reg = WorkflowRegistry::load_with_global(None).unwrap();
            assert_eq!(reg.workflows.len(), 1);
            assert!(reg.workflows.contains_key("default"));
            assert!(reg.default.is_some());
            assert_eq!(
                reg.default.as_ref().unwrap().description,
                "From_global_only"
            );
        });
    }
}
