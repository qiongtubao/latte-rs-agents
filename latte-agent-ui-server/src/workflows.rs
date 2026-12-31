//! Workflow 管理：列表/读取/新建/更新/删除/校验 + UI 测试运行状态。
//!
//! 文件格式与解析复用 `latte_agent_core::workflow`（`WorkflowDef`）。
//! 解析顺序与 core 一致：项目 `<cwd>/.latte/workflows.d/` 优先，
//! 全局 `$LATTE_HOME/workflows.d/`（或 `~/.latte/workflows.d/`）兜底，
//! 同名时项目副本遮蔽全局副本。
//!
//! 协议无关入口在 `crate::api`，HTTP 壳在 `crate::handlers`；
//! 实际执行引擎是 `latte_agent_core::workflow::run_workflow`。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use latte_agent_core::config::AgentConfig;
use latte_agent_core::controller::ChatEvent;
use latte_agent_core::workflow::{WorkflowDef, WorkflowStepDef};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

// ─── Types ────────────────────────────────────────────────────────

/// 一个 workflow 文件的来源：项目层（可编辑/删除）或全局层（只读，
/// 项目层 update 会生成遮蔽副本）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowSource {
    Project,
    Global,
}

/// `GET /api/workflows` 的列表条目。
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowSummary {
    pub name: String,
    pub description: String,
    pub steps_count: usize,
    pub source: WorkflowSource,
    pub file_path: String,
    /// 触发该 workflow 的斜杠命令（如 `/plan`），无则为 null。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// UI 表单模型：统一成 `speakers` + `prompt` 形态。加载 `role`/`task`
/// 形态的 def 时映射为 `speakers = [role]`、`prompt = task`；保存时
/// 始终写 `speakers` + `prompt`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepForm {
    pub id: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub speakers: Vec<String>,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub output_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_calls: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_token_budget: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_token_ratio: Option<f64>,
    #[serde(default)]
    pub context_overflow_restart: bool,
    /// **只读**的门禁摘要：契约、返工回环、取证要求。
    ///
    /// 表单编辑器不支持编辑这些字段（保存走 TOML 原文，见
    /// `PUT /api/workflows/:name/toml`），但必须**看得见** —— 它们决定
    /// "产出合格与否、要不要返工"，看不见就会像 2026-09-07 jemalloc 会话
    /// 那样：`learn.toml` 的 verify 步把 `require = ["KIND","PASS","FAIL"]`
    /// 写成了 AND 语义（任务书写的是"输出 PASS **或** FAIL"），这条契约
    /// 100% 不可能满足、每次都靠 advisor 兜底放行，而在 UI 上完全看不出
    /// 有这么一道门。
    ///
    /// 反序列化时忽略（`skip_deserializing`）：请求体里带不带都不影响，
    /// 也不会被误当成可写字段。
    #[serde(default, skip_deserializing)]
    pub gates: Vec<String>,
}

/// 新建/更新/校验的请求体（也是 detail 响应的表单部分）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowForm {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 触发该 workflow 的斜杠命令（如 `/plan`）。
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub max_rounds: Option<usize>,
    pub use_memory: Option<bool>,
    #[serde(default)]
    pub steps: Vec<StepForm>,
}

/// `GET /api/workflows/:name` 的响应：表单字段 + 来源 + 原始文件内容。
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowDetail {
    pub name: String,
    pub description: String,
    pub max_rounds: Option<usize>,
    pub use_memory: Option<bool>,
    pub steps: Vec<StepForm>,
    pub source: WorkflowSource,
    pub file_path: String,
    pub raw_toml: String,
    /// 触发该 workflow 的斜杠命令（如 `/plan`），无则为 null。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// `POST /api/workflows/validate` 的响应。
#[derive(Debug, Clone, Serialize)]
pub struct ValidateResponse {
    pub ok: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

// ─── Dirs ─────────────────────────────────────────────────────────

pub fn project_dir(cwd: &Path) -> PathBuf {
    cwd.join(".latte").join("workflows.d")
}

fn global_dir() -> Option<PathBuf> {
    std::env::var_os("LATTE_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".latte")))
        .map(|h| h.join("workflows.d"))
}

/// (dir, source) 列表，项目在前（与 core 的解析顺序一致）。
fn search_dirs(cwd: &Path) -> Vec<(PathBuf, WorkflowSource)> {
    let mut dirs = vec![(project_dir(cwd), WorkflowSource::Project)];
    if let Some(g) = global_dir() {
        dirs.push((g, WorkflowSource::Global));
    }
    dirs
}

/// 项目层或全局层是否存在该名字的 workflow。
pub fn exists(cwd: &Path, name: &str) -> bool {
    search_dirs(cwd)
        .iter()
        .any(|(dir, _)| dir.join(format!("{name}.toml")).exists())
        || latte_agent_core::workflow::has_builtin_workflow(name)
}

// ─── Form <-> Def mapping ─────────────────────────────────────────

/// 把一个 step 的门禁配置摘成人能读的短行，供表单 Tab 只读展示。
/// 空 = 这一步没有任何门禁（产出不校验、不返工）。
fn step_gate_summary(s: &WorkflowStepDef) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let c = &s.output_contract;
    if c.schema.is_some() {
        out.push("结果必须符合 JSON Schema".into());
    }
    if let Some(n) = c.min_chars {
        out.push(format!("产出至少 {n} 字符"));
    }
    if let Some(n) = c.max_chars {
        out.push(format!("产出最多 {n} 字符"));
    }
    if !c.require.is_empty() {
        out.push(format!(
            "必须**全部**包含（AND）：{}",
            c.require.join(" / ")
        ));
    }
    if !c.require_any.is_empty() {
        out.push(format!(
            "必须包含其中**任一**（OR）：{}",
            c.require_any.join(" / ")
        ));
    }
    if !c.forbid.is_empty() {
        out.push(format!("禁止出现：{}", c.forbid.join(" / ")));
    }
    if !c.last_line_prefix_any.is_empty() {
        out.push(format!(
            "末行需以其一开头：{}",
            c.last_line_prefix_any.join(" / ")
        ));
    }
    if !s.require_tools.is_empty() {
        out.push(format!(
            "本步必须调用过（AND）：{}",
            s.require_tools.join(" / ")
        ));
    }
    if !s.require_tools_any.is_empty() {
        out.push(format!(
            "本步必须调用过其一（OR）：{}",
            s.require_tools_any.join(" / ")
        ));
    }
    if s.require_plan_tasks {
        out.push("任务清单 JSON 机械校验（路径存在性 / 重叠 / 类型名）".into());
    }
    if s.require_learn_book {
        out.push("学习书目录结构校验（层级先主干后枝叶 / 推导章 / 锚点体量）".into());
    }
    if s.require_plan_submit {
        out.push("本步必须真的提交 plan".into());
    }
    if s.require_symbols_resolvable {
        out.push("反引号里的代码符号必须在仓库中可解析".into());
    }
    if let Some(cond) = &s.loop_until {
        let target = s.loop_back_to.as_deref().unwrap_or(&s.id);
        let max = s.max_iterations.unwrap_or(3).min(10);
        out.push(format!(
            "返工环：产出不含「{cond}」→ 跳回 '{target}' 重做，最多 {max} 轮"
        ));
    }
    if let Some(m) = &s.loop_abort_on {
        out.push(format!("产出含「{m}」→ 直接终止整个 workflow"));
    }
    if let Some(m) = &s.loop_no_release_on {
        out.push(format!("产出含「{m}」→ 迭代耗尽时禁止 advisor 复核放行"));
    }
    if s.max_retries > 0 {
        out.push(format!("契约不合格可重试 {} 次", s.max_retries));
    }
    if let Some(budget) = s.prompt_token_budget {
        out.push(format!("prompt 预算上限：{budget} tokens（绝对值）"));
    }
    if let Some(ratio) = s.prompt_token_ratio {
        out.push(format!(
            "prompt 预算 = 模型窗口 × {ratio}（动态，随解析到的模型伸缩）"
        ));
    }
    if !s.tools.is_empty() {
        out.push(format!("本步工具收窄为：{}", s.tools.join(" / ")));
    }
    out
}

fn step_to_form(s: &WorkflowStepDef) -> StepForm {
    StepForm {
        id: s.id.clone(),
        description: s.description.clone(),
        // `role`/`task` 形态 → speakers=[role] / prompt=task。
        speakers: s.roles(),
        prompt: s.task_text().to_string(),
        output_key: s.output_key.clone(),
        hard_timeout_secs: s.hard_timeout_secs,
        soft_timeout_secs: s.soft_timeout_secs,
        max_tool_calls: s.max_tool_calls,
        prompt_token_budget: s.prompt_token_budget,
        prompt_token_ratio: s.prompt_token_ratio,
        context_overflow_restart: s.context_overflow_restart,
        gates: step_gate_summary(s),
    }
}

/// def → 表单（加载路径；`role`/`task` 被归一成 `speakers`/`prompt`）。
pub fn form_from_def(wf: &WorkflowDef) -> WorkflowForm {
    WorkflowForm {
        name: wf.name.clone(),
        description: wf.description.clone(),
        max_rounds: wf.max_rounds,
        use_memory: wf.use_memory,
        steps: wf.steps.iter().map(step_to_form).collect(),
        command: wf.command.clone(),
    }
}

/// 表单 → 内存 def（测试运行未保存的编辑；始终 `speakers`/`prompt` 形态）。
pub fn def_from_form(form: &WorkflowForm) -> WorkflowDef {
    WorkflowDef {
        name: form.name.clone(),
        command: form.command.clone(),
        description: form.description.clone(),
        max_rounds: form.max_rounds,
        use_memory: form.use_memory,
        // 编辑器试运行不落暂存（保存走 toml 原文，不经此函数，
        // 不会丢 toml 里的 staging = true）。
        staging: false,
        source_dir: None,
        steps: form
            .steps
            .iter()
            .map(|s| WorkflowStepDef {
                book_action: None,
                id: s.id.clone(),
                description: s.description.clone(),
                role: None,
                task: String::new(),
                speakers: s.speakers.clone(),
                prompt: s.prompt.clone(),
                output_key: s.output_key.clone(),
                depends_on: vec![],
                max_retries: 0,
                // 请求预算档位只在 TOML 权威版可配；试运行走默认档。
                budget: None,
                max_requests: None,
                hard_timeout_secs: s.hard_timeout_secs,
                soft_timeout_secs: s.soft_timeout_secs,
                max_tool_calls: s.max_tool_calls,
                context_overflow_restart: s.context_overflow_restart,
                context_overflow_max_restarts: 2,
                context_overflow_files: vec![],
                read_path_allowlist: vec![],
                // 写白名单 / fan_out 同样只在 TOML 权威版可配。
                write_path_allowlist: vec![],
                fan_out: None,
                collect_plan_tasks: None,
                no_advisor: false,
                gate_invalidate: None,
                require_learn_skeleton: None,
                prompt_token_budget: s.prompt_token_budget,
                prompt_token_ratio: s.prompt_token_ratio,
                loop_until: None,
                loop_verdict_values: vec![],
                loop_back_to: None,
                // 按病灶路由返工目标（loop_back_routes）同样只在 TOML
                // 权威版可配；表单编辑器给空 map = 回落 loop_back_to
                // （现状行为）。
                loop_back_routes: Default::default(),
                loop_abort_on: None,
                // loop_no_release_on（返工环耗尽时禁止 advisor 语义放行的
                // 标记）同样只在 TOML 权威版可配。
                loop_no_release_on: None,
                max_iterations: None,
                workflow: None,
                output_from: None,
                export: Default::default(),
                output_contract: Default::default(),
                // 「本步必须真的调用过某工具」同样只在 TOML 权威版可配；
                // 表单编辑器的试运行不强制（空 = 不校验，现状行为）。
                require_tools: vec![],
                // 同上：OR 语义的取证要求与工具调用次数上限也只在 TOML
                // 权威版可配（空 = 不校验）。
                require_tools_any: vec![],
                tool_call_limits: Default::default(),
                // plan 提交硬校验同样只在 TOML 权威版可配；表单编辑器的
                // 试运行不强制（false = 现状行为）。
                require_plan_submit: false,
                // 结构化清单校验 / patch / 机械提交同样只在 TOML 权威版
                // 可配；表单编辑器的试运行给零值（不校验、不 patch、不
                // 机械提交 = 现状行为）。
                require_plan_tasks: false,
                // 拆分类清单的形状校验（needs_split 必须显式且为布尔、标题唯一）
                // 与「大纲 vs 清单」对账同样只在 TOML 权威版可配；表单编辑器的
                // 试运行给零值（不校验 = 现状行为）。
                require_needs_split: false,
                require_outline_against_plan: false,
                // 学习书目录结构校验同样只在 TOML 权威版可配。
                require_learn_book: false,
                // 符号可解析性校验同样只在 TOML 权威版可配（false = 现状行为）。
                require_symbols_resolvable: false,
                // 新门禁：UI 侧的表单构造用默认关（与 serde default 一致）——
                // 它只在调研型 workflow 的 TOML 里显式开。
                require_citations_observed: false,
                patch_from: None,
                submit_plan_from: None,
                // 大纲草案按 plan_id 落盘同样只在 TOML 权威版可配；
                // 表单编辑器的试运行不写草案（None = 现状行为）。
                outline_draft_from: None,
                // 学习章节号校验 / 结构化裁决 / 机械终审门 / 收敛度量 /
                // 历史反馈同样只在 TOML 权威版可配（零值 = 现状行为）。
                require_learn_chapters: false,
                require_verdict_json: false,
                gate_from: None,
                gate_attach: None,
                loop_progress_marker: None,
                max_iterations_on_progress: None,
                loop_carry_history: false,
                // step 级工具过滤仅 TOML 权威版可配；表单编辑器不支持，
                // 试运行给空（= 角色全集）。
                tools: vec![],
                // 可选 speaker 同样只在 TOML 权威版可配：表单里的
                // speakers 一律按无条件处理（空 = 无可选角色，现状行为）。
                // 保存走 TOML 原文，不经此函数，不会丢 toml 里的配置。
                optional_speakers: vec![],
                // step 级条件（when_any/unless_any）同样只在 TOML 权威版
                // 可配：表单编辑器的试运行一律无条件执行（空 = 现状行为）。
                when_any: vec![],
                unless_any: vec![],
                match_scope: Default::default(),
            })
            .collect(),
    }
}

// ─── Read ─────────────────────────────────────────────────────────

/// 列出全部 workflow：项目 + 全局，同名项目遮蔽全局，按名字排序。
/// 解析失败的文件不使整个列表失败——条目照常列出，description 带
/// 解析错误说明（编辑器里能看到并修）。
pub fn list(cwd: &Path) -> Vec<WorkflowSummary> {
    let mut out: Vec<WorkflowSummary> = Vec::new();
    for (dir, source) in search_dirs(cwd) {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                continue;
            }
            let name = match path.file_stem().and_then(|s| s.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };
            let (description, steps_count, command) = match std::fs::read_to_string(&path) {
                Ok(raw) => match toml::from_str::<WorkflowDef>(&raw) {
                    Ok(wf) => (wf.description, wf.steps.len(), wf.command),
                    Err(e) => (format!("(parse error: {e})"), 0, None),
                },
                Err(_) => (String::new(), 0, None),
            };
            out.push(WorkflowSummary {
                name,
                description,
                steps_count,
                source,
                file_path: path.display().to_string(),
                command,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// 读取单个 workflow（项目优先，全局兜底），带原始文件内容。
pub fn get(cwd: &Path, name: &str) -> Result<WorkflowDetail, String> {
    for (dir, source) in search_dirs(cwd) {
        let path = dir.join(format!("{name}.toml"));
        if !path.exists() {
            continue;
        }
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let wf: WorkflowDef = toml::from_str(&raw)
            .map_err(|e| format!("invalid workflow {}: {e}", path.display()))?;
        let form = form_from_def(&wf);
        return Ok(WorkflowDetail {
            name: form.name,
            description: form.description,
            max_rounds: form.max_rounds,
            use_memory: form.use_memory,
            steps: form.steps,
            source,
            file_path: path.display().to_string(),
            raw_toml: raw,
            command: wf.command,
        });
    }
    Err(format!("workflow '{name}' not found"))
}

// ─── Write ────────────────────────────────────────────────────────

/// 把表单写进 toml_edit 文档（已有文件原地改值，保住文件头注释；
/// `[[steps]]` 整段重建）。保存永远是 `speakers` + `prompt` 形态。
fn fill_doc(doc: &mut toml_edit::DocumentMut, form: &WorkflowForm) {
    use toml_edit::{value, Array, ArrayOfTables, Item, Table};

    doc["name"] = value(form.name.clone());
    doc["description"] = value(form.description.clone());
    match &form.command {
        Some(cmd) => {
            doc["command"] = value(cmd.clone());
        }
        None => {
            doc.remove("command");
        }
    }
    if let Some(enabled) = form.use_memory {
        doc["use_memory"] = value(enabled);
    } else {
        doc.remove("use_memory");
    }
    match form.max_rounds {
        Some(r) => {
            doc["max_rounds"] = value(r as i64);
        }
        None => {
            doc.remove("max_rounds");
        }
    }
    let mut aot = ArrayOfTables::new();
    for s in &form.steps {
        let mut t = Table::new();
        t["id"] = value(s.id.clone());
        if !s.description.is_empty() {
            t["description"] = value(s.description.clone());
        }
        let mut speakers = Array::new();
        for sp in &s.speakers {
            speakers.push(sp.as_str());
        }
        t["speakers"] = value(speakers);
        t["prompt"] = value(s.prompt.clone());
        if let Some(k) = &s.output_key {
            t["output_key"] = value(k.clone());
        }
        aot.push(t);
    }
    doc["steps"] = Item::ArrayOfTables(aot);
}

/// 新文件的注释头（config/workflows/bug_triage.toml 的精简版）。
fn new_file_header(name: &str) -> String {
    format!(
        "# Workflow: {name}\n\
         # Steps run in order; each speaker sees the previous speakers' output in the same step.\n\
         # Prompt vars: {{{{topic}}}} plus any step's output_key ({{{{key}}}}).\n\n"
    )
}

/// 新建项目层 workflow：`<cwd>/.latte/workflows.d/<name>.toml`。
/// 名字已存在（项目或全局）时报错。
pub fn create(cwd: &Path, form: &WorkflowForm) -> Result<WorkflowDetail, String> {
    if exists(cwd, &form.name) {
        return Err(format!("workflow '{}' already exists", form.name));
    }
    let dir = project_dir(cwd);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let path = dir.join(format!("{}.toml", form.name));
    let mut doc = toml_edit::DocumentMut::new();
    fill_doc(&mut doc, form);
    std::fs::write(&path, format!("{}{}", new_file_header(&form.name), doc))
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    get(cwd, &form.name)
}

/// 更新项目层 workflow。项目副本已存在 → toml_edit 原地更新；只有
/// 全局副本 → 在项目层生成遮蔽副本。`form.name != name` 即重命名：
/// 写完新文件后删掉旧的项目副本。
pub fn update(cwd: &Path, name: &str, form: &WorkflowForm) -> Result<WorkflowDetail, String> {
    if !exists(cwd, name) {
        return Err(format!("workflow '{name}' not found"));
    }
    let dir = project_dir(cwd);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let path = dir.join(format!("{}.toml", form.name));
    let existing = std::fs::read_to_string(&path).ok();
    let mut doc: toml_edit::DocumentMut = match &existing {
        Some(c) => c
            .parse()
            .map_err(|e| format!("parse {}: {e}", path.display()))?,
        None => toml_edit::DocumentMut::new(),
    };
    fill_doc(&mut doc, form);
    let output = if existing.is_some() {
        doc.to_string()
    } else {
        format!("{}{}", new_file_header(&form.name), doc)
    };
    std::fs::write(&path, output).map_err(|e| format!("write {}: {e}", path.display()))?;
    if form.name != name {
        let old = dir.join(format!("{name}.toml"));
        if old.exists() {
            std::fs::remove_file(&old).map_err(|e| format!("remove {}: {e}", old.display()))?;
        }
    }
    get(cwd, &form.name)
}

/// 只删项目层副本；只有全局副本时报错（全局文件不属于本工作区）。
pub fn delete(cwd: &Path, name: &str) -> Result<(), String> {
    let path = project_dir(cwd).join(format!("{name}.toml"));
    if path.exists() {
        return std::fs::remove_file(&path).map_err(|e| format!("remove {}: {e}", path.display()));
    }
    if exists(cwd, name) {
        return Err(format!(
            "workflow '{name}' only exists in the global config; refusing to delete it"
        ));
    }
    Err(format!("workflow '{name}' not found"))
}

// ─── Validate ─────────────────────────────────────────────────────

/// 提取 prompt 里的 `{{var}}` 占位符。
fn extract_placeholders(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        match after.find("}}") {
            Some(end) => {
                let name = after[..end].trim();
                if !name.is_empty() {
                    out.push(name.to_string());
                }
                rest = &after[end + 2..];
            }
            None => break,
        }
    }
    out
}

/// 表单校验。errors 阻断保存/运行；warnings 仅提示。
pub fn validate(form: &WorkflowForm, merged: &AgentConfig) -> ValidateResponse {
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // 名字：^[a-z0-9][a-z0-9_]*$
    let mut chars = form.name.chars();
    let valid_name = chars
        .next()
        .map(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .unwrap_or(false)
        && form
            .name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !valid_name {
        errors.push(format!(
            "invalid name '{}': must match ^[a-z0-9][a-z0-9_]*$",
            form.name
        ));
    }

    if form.steps.is_empty() {
        errors.push("workflow has no steps".into());
    }

    // step id：非空 + 唯一。
    let mut seen_ids: HashSet<&str> = HashSet::new();
    for step in &form.steps {
        if step.id.trim().is_empty() {
            errors.push("step id must not be empty".into());
        } else if !seen_ids.insert(step.id.as_str()) {
            errors.push(format!("duplicate step id '{}'", step.id));
        }
    }

    // speakers：非空、不是 advisor（monitor-only）、存在于 merged.roles。
    for step in &form.steps {
        if step.speakers.is_empty() {
            errors.push(format!("step '{}': speakers must not be empty", step.id));
        }
        for sp in &step.speakers {
            if sp == "advisor" {
                errors.push(format!(
                    "step '{}': 'advisor' is monitor-only; use reviewer for workflow tasks",
                    step.id
                ));
            } else if !merged.roles.contains_key(sp) {
                errors.push(format!(
                    "step '{}': role '{sp}' not found in config",
                    step.id
                ));
            }
        }
        if step.prompt.trim().is_empty() {
            warnings.push(format!("step '{}': prompt is empty", step.id));
        }
    }

    // output_key 跨 step 重复 → warning。
    let mut seen_keys: HashSet<&str> = HashSet::new();
    for step in &form.steps {
        if let Some(k) = &step.output_key {
            if !seen_keys.insert(k.as_str()) {
                warnings.push(format!("output_key '{k}' is set by more than one step"));
            }
        }
    }

    // prompt 里的未知 {{var}}（不是 topic、不是任何 step 的 output_key）→ warning。
    for step in &form.steps {
        for var in extract_placeholders(&step.prompt) {
            if var != "topic" && !seen_keys.contains(var.as_str()) {
                warnings.push(format!(
                    "step '{}': unknown variable '{{{{{var}}}}}'",
                    step.id
                ));
            }
        }
    }

    ValidateResponse {
        ok: errors.is_empty(),
        errors,
        warnings,
    }
}

// ─── Test-run state ───────────────────────────────────────────────

struct ActiveRun {
    tx: broadcast::Sender<ChatEvent>,
    cancel: Arc<AtomicBool>,
    /// 当前 run 的 id（`wfui-<micros>`），保留给状态查询/日志。
    #[allow(dead_code)]
    run_id: String,
    /// 已发送事件的回放缓冲：前端先 POST run 再连 SSE，连接建立前
    /// 发出的 Started/Step 事件靠它补发，避免丢开头的事件。
    history: Vec<ChatEvent>,
}

/// UI 测试运行的全局状态（一个 backend 同时只允许一个测试运行）。
/// 模式同 `self_loop::SelfLoopState`。
#[derive(Default)]
pub(crate) struct WorkflowRunState {
    inner: parking_lot::RwLock<Option<ActiveRun>>,
}

impl WorkflowRunState {
    /// 原子 start：检查-登记一把锁内完成，关闭旧 is_active()→start()
    /// TOCTOU——两个并发请求都过 is_active，都跑 start，后者的 tx/
    /// cancel/run_id 会覆盖前者的，第一次跑的事件永远到不了 SSE 客户端
    /// （tx 换了）、cancel flag 没人观察。try_start 在写锁内一次性 set，
    /// 返回 `Err(())` 让 caller 直接 409。
    pub(crate) fn try_start(
        &self,
        tx: broadcast::Sender<ChatEvent>,
        cancel: Arc<AtomicBool>,
        run_id: String,
    ) -> Result<(), ()> {
        let mut g = self.inner.write();
        if g.is_some() {
            return Err(());
        }
        *g = Some(ActiveRun {
            tx,
            cancel,
            run_id,
            history: Vec::new(),
        });
        Ok(())
    }

    /// 转发一条事件：同一把写锁内先记录回放再广播。与
    /// `subscribe_with_history`（读锁内建 receiver + 快照 history）
    /// 互斥，保证订阅前的事件只在 history、订阅后的只走 broadcast，
    /// 不丢不重。
    pub(crate) fn broadcast(&self, ev: ChatEvent) {
        if let Some(a) = self.inner.write().as_mut() {
            a.history.push(ev.clone());
            let _ = a.tx.send(ev);
        }
    }

    /// stop：置 cancel flag（运行中的 engine 在下一个 step/speaker 边界退出）。
    pub(crate) fn cancel(&self) {
        if let Some(a) = self.inner.read().as_ref() {
            a.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// 订阅并带回放缓冲：receiver 与 history 快照在同一把读锁内取出，
    /// 与 `broadcast`（写锁内记录 + 发送）互斥 —— 订阅前的事件只在
    /// history 里，订阅后的只走 broadcast，不丢不重。
    pub(crate) fn subscribe_with_history(
        &self,
    ) -> (Vec<ChatEvent>, broadcast::Receiver<ChatEvent>) {
        match self.inner.read().as_ref() {
            Some(a) => {
                let rx = a.tx.subscribe();
                (a.history.clone(), rx)
            }
            None => (Vec::new(), broadcast::channel::<ChatEvent>(1).1),
        }
    }

    /// 运行结束（ok/failed/cancelled）后清掉状态。
    pub(crate) fn clear(&self) {
        *self.inner.write() = None;
    }
}

// ─── Tests ────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use latte_agent_core::role::RoleTemplate;

    /// 并发 try_start 两个 run：只第一个成功，第二个返回 Err。
    /// 修前用 `is_active()`+`start()` 双锁调用会有 TOCTOU——后者会
    /// 覆盖前者的 tx/cancel/run_id，导致第一次跑的事件到不了 SSE。
    #[test]
    fn concurrent_try_start_only_one_succeeds() {
        use std::sync::Arc;
        let s = WorkflowRunState::default();
        let (tx1, _rx1) = tokio::sync::broadcast::channel::<ChatEvent>(1);
        let (tx2, _rx2) = tokio::sync::broadcast::channel::<ChatEvent>(1);
        let r1 = s.try_start(
            tx1,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            "run-1".into(),
        );
        let r2 = s.try_start(
            tx2,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            "run-2".into(),
        );
        assert!(r1.is_ok());
        assert!(r2.is_err(), "并发第二个必须 409，修复前会覆盖前者");
        // 跑完第一个后 clear，第二个应该能正常起。
        s.clear();
        let (tx3, _rx3) = tokio::sync::broadcast::channel::<ChatEvent>(1);
        let r3 = s.try_start(
            tx3,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            "run-3".into(),
        );
        assert!(r3.is_ok(), "clear 后必须能再次起 run");
    }

    fn merged_with_roles(ids: &[&str]) -> AgentConfig {
        let mut cfg = AgentConfig::default();
        for id in ids {
            cfg.roles.insert(
                id.to_string(),
                RoleTemplate {
                    id: id.to_string(),
                    name: id.to_string(),
                    category: "test".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "[t]".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            );
        }
        cfg
    }

    fn one_step_form(name: &str, speakers: Vec<String>, prompt: &str) -> WorkflowForm {
        WorkflowForm {
            name: name.into(),
            description: String::new(),
            max_rounds: None,
            use_memory: None,
            steps: vec![StepForm {
                id: "s1".into(),
                description: String::new(),
                speakers,
                prompt: prompt.into(),
                output_key: None,
                hard_timeout_secs: None,
                soft_timeout_secs: None,
                max_tool_calls: None,
                prompt_token_budget: None,
                prompt_token_ratio: None,
                context_overflow_restart: false,
                gates: Vec::new(),
            }],
            command: None,
        }
    }

    #[test]
    fn validate_rejects_bad_name() {
        let merged = merged_with_roles(&["pm"]);
        for bad in ["", "Bad", "my-workflow", "1 wf", "workflow!"] {
            let v = validate(
                &one_step_form(bad, vec!["pm".into()], "do {{topic}}"),
                &merged,
            );
            assert!(!v.ok, "name {bad:?} should be invalid");
            assert!(v.errors.iter().any(|e| e.contains("invalid name")));
        }
        let v = validate(
            &one_step_form("ok_name1", vec!["pm".into()], "do {{topic}}"),
            &merged,
        );
        assert!(v.ok, "valid form failed: {:?}", v.errors);
    }

    #[test]
    fn validate_rejects_unknown_role() {
        let merged = merged_with_roles(&["pm"]);
        let v = validate(
            &one_step_form("wf", vec!["ghost".into()], "do {{topic}}"),
            &merged,
        );
        assert!(!v.ok);
        assert!(v
            .errors
            .iter()
            .any(|e| e.contains("role 'ghost' not found")));
    }

    #[test]
    fn validate_rejects_advisor() {
        let merged = merged_with_roles(&["pm", "advisor"]);
        let v = validate(
            &one_step_form("wf", vec!["advisor".into()], "do {{topic}}"),
            &merged,
        );
        assert!(!v.ok);
        assert!(v.errors.iter().any(|e| e.contains("monitor-only")));
    }

    #[test]
    fn validate_warns_unknown_var_and_dup_output_key() {
        let merged = merged_with_roles(&["pm"]);
        let form = WorkflowForm {
            name: "wf".into(),
            description: String::new(),
            max_rounds: None,
            use_memory: None,
            steps: vec![
                StepForm {
                    id: "a".into(),
                    description: String::new(),
                    speakers: vec!["pm".into()],
                    prompt: "draft {{topic}}".into(),
                    output_key: Some("draft".into()),
                    hard_timeout_secs: None,
                    soft_timeout_secs: None,
                    max_tool_calls: None,
                    gates: Vec::new(),
                    prompt_token_budget: None,
                    prompt_token_ratio: None,
                    context_overflow_restart: false,
                },
                StepForm {
                    id: "b".into(),
                    description: String::new(),
                    speakers: vec!["pm".into()],
                    prompt: "refine {{draft}} with {{missing}}".into(),
                    output_key: Some("draft".into()),
                    hard_timeout_secs: None,
                    soft_timeout_secs: None,
                    max_tool_calls: None,
                    gates: Vec::new(),
                    prompt_token_budget: None,
                    prompt_token_ratio: None,
                    context_overflow_restart: false,
                },
            ],
            command: None,
        };
        let v = validate(&form, &merged);
        assert!(v.ok, "errors: {:?}", v.errors);
        // {{draft}} 是已知 output_key → 不警告；{{missing}} → 警告；重复 output_key → 警告。
        assert!(v.warnings.iter().any(|w| w.contains("{{missing}}")));
        assert!(!v.warnings.iter().any(|w| w.contains("{{draft}}}'")));
        assert!(v.warnings.iter().any(|w| w.contains("more than one step")));
    }

    #[test]
    fn list_project_shadows_global() {
        let base = std::env::temp_dir().join(format!(
            "wf-list-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let project = base.join("project");
        let global = base.join("global");
        std::fs::create_dir_all(project.join(".latte/workflows.d")).unwrap();
        std::fs::create_dir_all(global.join("workflows.d")).unwrap();
        std::fs::write(
            global.join("workflows.d/shared.toml"),
            "name = \"shared\"\ndescription = \"global copy\"\n[[steps]]\nid = \"s\"\nspeakers = [\"pm\"]\nprompt = \"x\"\n",
        )
        .unwrap();
        std::fs::write(
            global.join("workflows.d/global_only.toml"),
            "name = \"global_only\"\ndescription = \"only global\"\n[[steps]]\nid = \"s\"\nspeakers = [\"pm\"]\nprompt = \"x\"\n",
        )
        .unwrap();
        std::fs::write(
            project.join(".latte/workflows.d/shared.toml"),
            "name = \"shared\"\ndescription = \"project copy\"\n[[steps]]\nid = \"s\"\nspeakers = [\"pm\"]\nprompt = \"x\"\n[[steps]]\nid = \"t\"\nspeakers = [\"pm\"]\nprompt = \"y\"\n",
        )
        .unwrap();

        let prev = std::env::var_os("LATTE_HOME");
        std::env::set_var("LATTE_HOME", &global);
        let list = list(&project);
        match prev {
            Some(v) => std::env::set_var("LATTE_HOME", v),
            None => std::env::remove_var("LATTE_HOME"),
        }

        let shared = list
            .iter()
            .find(|s| s.name == "shared")
            .expect("shared listed");
        assert_eq!(shared.description, "project copy", "项目副本必须遮蔽全局");
        assert_eq!(shared.source, WorkflowSource::Project);
        assert_eq!(shared.steps_count, 2);
        let g = list
            .iter()
            .find(|s| s.name == "global_only")
            .expect("global_only listed");
        assert_eq!(g.source, WorkflowSource::Global);
        assert!(
            list.windows(2).all(|w| w[0].name <= w[1].name),
            "按名字排序"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn create_update_delete_roundtrip() {
        let base = std::env::temp_dir().join(format!(
            "wf-crud-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).unwrap();

        let form = one_step_form("demo", vec!["pm".into()], "do {{topic}}");
        let detail = create(&base, &form).expect("create");
        assert_eq!(detail.source, WorkflowSource::Project);
        assert!(detail.raw_toml.contains("# Workflow: demo"));
        // 重名 create → 冲突。
        assert!(create(&base, &form).unwrap_err().contains("already exists"));
        // update 原地改（项目副本存在）。
        let mut form2 = form.clone();
        form2.description = "v2".into();
        let detail = update(&base, "demo", &form2).expect("update");
        assert_eq!(detail.description, "v2");
        // rename：新文件写入，旧项目副本删除。
        let mut form3 = form2.clone();
        form3.name = "demo_renamed".into();
        let detail = update(&base, "demo", &form3).expect("rename");
        assert_eq!(detail.name, "demo_renamed");
        assert!(!base.join(".latte/workflows.d/demo.toml").exists());
        // delete 项目副本。
        delete(&base, "demo_renamed").expect("delete");
        assert!(delete(&base, "demo_renamed")
            .unwrap_err()
            .contains("not found"));

        let _ = std::fs::remove_dir_all(&base);
    }
    /// 门禁摘要必须把「AND 语义的 require」和「OR 语义的 require_any」
    /// 区分显示出来 —— 这正是 2026-09-07 jemalloc 会话踩的坑：
    /// `learn.toml` 的 verify 步写了 `require = ["KIND","PASS","FAIL"]`
    /// （AND），而任务书要的是「输出 PASS **或** FAIL」，于是这条契约
    /// 100% 不可能满足、每次靠 advisor 兜底放行，UI 上却看不出有这道门。
    #[test]
    fn gate_summary_distinguishes_and_from_or_and_shows_rework_loop() {
        let raw = r#"
name = "wf"
[[steps]]
id = "verify"
speakers = ["reviewer", "programmer"]
task = "校验"
loop_until = "VERDICT: PASS"
loop_back_to = "write"
max_iterations = 2
require_tools_any = ["read", "search"]
require_symbols_resolvable = true
[steps.output_contract]
min_chars = 50
require_any = ["VERDICT: PASS", "VERDICT: FAIL"]
"#;
        let wf: latte_agent_core::workflow::WorkflowDef = toml::from_str(raw).unwrap();
        let gates = step_gate_summary(&wf.steps[0]);
        let joined = gates.join(" | ");
        assert!(joined.contains("任一"), "OR 语义要标明: {joined}");
        assert!(joined.contains("VERDICT: PASS"), "{joined}");
        assert!(joined.contains("至少 50 字符"), "{joined}");
        assert!(
            joined.contains("跳回 'write'") && joined.contains("最多 2 轮"),
            "返工环要写清跳哪一步、最多几轮: {joined}"
        );
        assert!(
            joined.contains("其一（OR）：read / search"),
            "取证要求: {joined}"
        );
        assert!(joined.contains("符号必须"), "符号可解析要求: {joined}");

        // AND 语义要显式标 AND，别和 OR 混淆。
        let and_raw = r#"
name = "wf"
[[steps]]
id = "v"
task = "t"
[steps.output_contract]
require = ["KIND", "PASS", "FAIL"]
"#;
        let wf2: latte_agent_core::workflow::WorkflowDef = toml::from_str(and_raw).unwrap();
        let g2 = step_gate_summary(&wf2.steps[0]).join(" | ");
        assert!(g2.contains("全部"), "AND 语义要标明「全部」: {g2}");
        assert!(g2.contains("AND"), "{g2}");
        assert!(g2.contains("KIND / PASS / FAIL"), "{g2}");
    }

    /// 没有任何门禁的 step → 空列表（前端据此显示「不校验、不返工」）。
    #[test]
    fn gate_summary_is_empty_when_step_has_no_gates() {
        let raw = r#"
name = "wf"
[[steps]]
id = "plain"
task = "做点事"
"#;
        let wf: latte_agent_core::workflow::WorkflowDef = toml::from_str(raw).unwrap();
        assert!(step_gate_summary(&wf.steps[0]).is_empty());
    }

    #[test]
    fn step_form_round_trips_budget_and_restart_fields() {
        let toml_str = r#"
name = "budget_test"
description = "test"
[[steps]]
id = "s1"
role = "proofreader"
task = "verify text"
output_key = "out"
context_overflow_restart = true
prompt_token_budget = 50000
prompt_token_ratio = 0.85
"#;
        let def: WorkflowDef = toml::from_str(toml_str).unwrap();
        let form = form_from_def(&def);
        assert_eq!(form.steps[0].prompt_token_budget, Some(50_000));
        assert_eq!(form.steps[0].prompt_token_ratio, Some(0.85));
        assert!(form.steps[0].context_overflow_restart);

        let back = def_from_form(&form);
        assert_eq!(back.steps[0].prompt_token_budget, Some(50_000));
        assert_eq!(back.steps[0].prompt_token_ratio, Some(0.85));
        assert!(back.steps[0].context_overflow_restart);
    }

    /// `gates` 是只读的：反序列化时忽略，请求体里带了也不会被当成可写字段。
    #[test]
    fn gates_field_is_ignored_on_deserialize() {
        let json = r#"{"id":"s","description":"","speakers":[],"prompt":"p",
                       "output_key":null,"gates":["伪造的门禁"]}"#;
        let f: StepForm = serde_json::from_str(json).unwrap();
        assert!(f.gates.is_empty(), "gates 不该从请求体读入: {:?}", f.gates);
        assert_eq!(f.id, "s");
    }
}
