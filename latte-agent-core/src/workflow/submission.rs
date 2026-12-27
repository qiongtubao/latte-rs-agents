//! One result channel per workflow speaker, shared by serial and DAG dispatch.
//! Rejected drafts can survive an interrupted turn. Publication and effect checks remain
//! the responsibility of the workflow, after this channel returns.
use super::*;
use super::revision::{Issue, Rejection};
use serde_json::{json, Value};
use std::sync::atomic::AtomicU32;

pub(crate) const NAME: &str = "structured_output";
pub(crate) type RecordDecoder = Arc<dyn Fn(&[Value]) -> Result<Value, Rejection> + Send + Sync>;

// A graph planner can receive just the missing record on retry. Only
// join batches if the same strict decoder accepts their entire union.
// It checks all ids, duplicates and fields and restores blueprint order.
fn complete_records(base: &Value, incoming: &Value, decode: &RecordDecoder) -> Option<Value> {
    if base.as_object()?.len() != 1 || incoming.as_object()?.len() != 1 {
        return None;
    }
    let old = base.get("records")?.as_array()?;
    let new = incoming.get("records")?.as_array()?;
    if old.is_empty() || new.is_empty() || old.len() > 74 || new.len() > 74 {
        return None;
    }
    // A rejected row may be raw JSONL or a parsed object with invalid fields.
    // Only replace an identifiable broken slot, never a valid sibling.
    use crate::code2book::records::valid_graph_copy;
    let mut rows = old.clone();
    for row in new {
        let id = row.get("record")?.as_str()?;
        let mut slots = rows.iter_mut().filter(|old| {
            if old.get("record").and_then(Value::as_str) == Some(id) {
                return !valid_graph_copy(old) && valid_graph_copy(row);
            }
            let Some(line) = old.as_str() else { return false };
            let Some(rest) = line.strip_prefix('{')
                .and_then(|s| s.trim_start().strip_prefix(r#""record""#))
                .and_then(|s| s.trim_start().strip_prefix(':'))
            else { return false };
            let mut ids = serde_json::Deserializer::from_str(rest).into_iter::<String>();
            matches!(ids.next(), Some(Ok(found)) if found == id)
                && rest[ids.byte_offset()..].trim_start().starts_with(',')
        });
        if let Some(slot) = slots.next() {
            if slots.next().is_some() { return None; }
            *slot = row.clone();
        } else {
            if rows.len() >= 74 { return None; }
            rows.push(row.clone());
        }
    }
    decode(&rows).ok()?;
    Some(json!({"records":rows}))
}

// The review ledger identifies fields by stable article key, while the
// existing update protocol addresses the actual submitted array by index.
// Never point at a parent, guess a row or use the order of the review batch.
fn article_rejection(mut failure: Rejection, keys: &[String], value: &Value) -> Rejection {
    if !failure.issues.is_empty() {
        return failure;
    }
    let Some(fields) = failure.message.strip_prefix(super::review::UNCHANGED_FIELDS) else {
        return failure;
    };
    let Some(rows) = value.get("articles").and_then(Value::as_array) else {
        return failure;
    };
    let paths = fields.split('、').map(|field| {
        let (key, name) = field.strip_prefix("articles.")?.split_once('.')?;
        if !keys.iter().any(|k| k == key) {
            return None;
        }
        let mut matches = rows.iter().enumerate().filter(|(_, row)| row["key"] == key);
        let (index, _) = matches.next()?;
        if matches.next().is_some() || name == "key" {
            return None;
        }
        let mut path = format!("/articles/{index}");
        for segment in name.split('.') {
            path.push('/');
            path.push_str(&super::revision::pointer_key(segment));
        }
        value.pointer(&path)?;
        Some(Issue { path, code: "unchanged".into(), message: field.to_owned() })
    }).collect::<Option<Vec<_>>>();
    if let Some(issues) = paths {
        failure.issues = issues;
    }
    failure
}

// Keep valid siblings when the next response supplies just the missing
// fields. A prior candidate is not authority for additional slots: only
// the complete, scoped domain validator can authorize their union.
fn merge_prose_delta(
    keys: &[String], prior: &Value, incoming: &Value, check: Option<&Check>,
) -> Option<Value> {
    let [key] = keys else { return None };
    fn fields(key: &str, value: &Value) -> Option<serde_json::Map<String, Value>> {
        let obj = value.as_object()?;
        let row = if obj.len() == 1 && obj.contains_key("articles") {
            let [row] = value["articles"].as_array()?.as_slice() else {
                return None;
            };
            if row["key"].as_str()? != key {
                return None;
            }
            row.as_object()?
        } else if obj.len() == 1 && obj.get(key).is_some_and(Value::is_object) {
            obj[key].as_object()?
        } else {
            obj
        };
        let mut row = row.clone();
        if let Some(coverage) = row.remove("coverage") {
            for (name, value) in coverage.as_object()? {
                if !matches!(name.as_str(), "condition" | "observe")
                    || row.insert(name.clone(), value.clone()).is_some()
                {
                    return None;
                }
            }
        }
        row.iter()
            .all(|(name, v)| match name.as_str() {
                "key" => v.as_str() == Some(key),
                "title" | "question" | "condition" | "observe" | "contrast_condition"
                | "contrast_observe" => v.is_string(),
                _ => false,
            })
            .then_some(row)
    }
    let mut merged = fields(key, prior)?;
    merged.remove("key");
    // A single-article retry may echo the replacement map without its
    // envelope. Resolve only literal top-level slots in this staged object.
    // Never infer a revision, traverse nested paths or add missing fields.
    if let Some(delta) = incoming.as_object().filter(|o| {
        !o.is_empty() && o.keys().all(|path| path.starts_with('/'))
    }) {
        for (path, value) in delta {
            let slot = path.strip_prefix('/')?;
            if !value.is_string() || prior.get(slot) != merged.get(slot) {
                return None;
            }
            *merged.get_mut(slot)? = value.clone();
        }
        return Some(Value::Object(merged));
    }
    let mut changes = fields(key, incoming)?;
    changes.remove("key");
    if changes.is_empty() || merged.keys().all(|k| changes.contains_key(k)) {
        return None;
    }
    let extends = changes.keys().any(|k| !merged.contains_key(k));
    merged.extend(changes);
    let merged = Value::Object(merged);
    if extends {
        check?(&merged.to_string()).ok()?;
    }
    Some(merged)
}

// A scoped reviewer may receive one complete article patch per line.
// Accept only distinct in-scope keys and no sibling operations. Stage and
// validate the combined result once, so a bad line cannot partially apply.
fn article_lines(text: &str, keys: &[String]) -> Option<Value> {
    let mut articles = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        if articles.len() >= keys.len() {
            return None;
        }
        let mut envelope: Value = serde_json::from_str(line).ok()?;
        if envelope.as_object()?.len() != 1 {
            return None;
        }
        let rows = envelope.get_mut("articles")?.as_array_mut()?;
        if rows.len() != 1 {
            return None;
        }
        let row = rows.pop()?;
        let key = row.get("key")?.as_str()?;
        if !keys.iter().any(|k| k == key) || !seen.insert(key.to_owned()) {
            return None;
        }
        articles.push(row);
    }
    (articles.len() > 1).then(|| json!({"articles":articles}))
}

// Keep a malformed line at its original index for atomic JSON Pointer edits.
// A complete legacy object remains on the existing submission path.
fn record_batch(raw: &str) -> Option<Value> {
    let raw = raw.trim();
    let body = raw.strip_prefix("```jsonl").or_else(|| raw.strip_prefix("```json"))
        .and_then(|s| s.strip_suffix("```")).unwrap_or(raw).trim();
    if !body.contains(r#""record""#) { return None; }
    // A provider can wrap one record across physical lines. Accept only
    // a fully consumed stream of record objects; otherwise preserve the
    // original indices for the existing malformed-line correction path.
    // Some transports leak the complete DSML closing sequence after
    // JSONL. Only allow the exact terminal frame on the strict path.
    // Malformed input still goes through correction with its original lines.
    const CLOSERS: &str = "</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";
    let payload = body.strip_suffix(CLOSERS).unwrap_or(body);
    let stream = serde_json::Deserializer::from_str(payload).into_iter::<Value>();
    if let Ok(rows) = stream.take(75).collect::<Result<Vec<_>, _>>() {
        if (1..=74).contains(&rows.len()) && rows.iter().all(|r| r.get("record").is_some()) {
            return Some(json!({"records":rows}));
        }
    }
    let mut records = Vec::new();
    let mut recognized = false;
    for line in body.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if records.len() >= 74 { return None; }
        let row: Value = serde_json::from_str(line).unwrap_or_else(|_| Value::String(line.into()));
        recognized |= row.get("record").is_some();
        records.push(row);
    }
    recognized.then(|| json!({"records":records}))
}

pub(super) type Check = Arc<dyn Fn(&str) -> Result<(), Rejection> + Send + Sync>;

// Capture only the upstream values actually used by mechanical checks.
pub(super) fn upstream_check(
    step: &WorkflowStepDef,
    vars: &HashMap<String, String>,
    cwd: &Path,
) -> Option<Check> {
    let patch = step
        .patch_from
        .as_ref()
        .map(|k| vars.get(k).cloned().unwrap_or_default());
    let outline = step
        .require_outline_against_plan
        .then(|| vars.get("draft").cloned().unwrap_or_default());
    let book = step
        .require_learn_book
        .then(|| vars.get("plan").cloned().unwrap_or_default());
    if patch.is_none() && outline.is_none() && book.is_none() {
        return None;
    }
    let cwd = cwd.to_path_buf();
    Some(Arc::new(move |text| {
        if let Some(draft) = &patch {
            apply_task_patch(draft, text, &cwd)?;
        }
        if let Some(plan) = &outline {
            check_outline_against_plan(plan, text)?;
        }
        if let Some(plan) = &book {
            check_learn_book_against_breakdown(text, plan)?;
        }
        Ok(())
    }))
}

pub(super) fn schema(schema: &Value) -> Result<jsonschema::Validator, String> {
    if schema["type"] != "object" {
        return Err("output_contract.schema 顶层必须声明 type = object".into());
    }
    // jsonschema's network and filesystem resolvers are disabled in Cargo.
    jsonschema::validator_for(schema).map_err(|e| format!("output_contract.schema 无效：{e}"))
}

fn object(text: &str) -> Result<Value, String> {
    let text = text.trim();
    let body = text
        .strip_prefix("```json")
        .and_then(|s| s.strip_suffix("```"))
        .unwrap_or(text);
    serde_json::from_str(body).map_err(|e| format!("需要完整 JSON 对象：{e}"))
}

fn validate(validator: &jsonschema::Validator, value: &Value) -> Result<(), Rejection> {
    let issues: Vec<_> = validator.iter_errors(value).take(33).map(|e| Issue {
        path: e.instance_path.to_string(),
        code: e.schema_path.as_str().rsplit('/').next().unwrap_or("schema").to_owned(),
        message: output_excerpt(&e.to_string(), 240),
    }).collect();
    if issues.is_empty() {
        return Ok(());
    }
    let message = issues.iter().take(32).map(|e| format!("{}: {}", e.path, e.message))
        .collect::<Vec<_>>().join("\n");
    Err(Rejection { message, issues })
}

pub(super) fn verify(schema_value: &Value, text: &str) -> Result<(), String> {
    validate(&schema(schema_value)?, &object(text)?).map_err(|e| e.message)
}

// Conservative subset for providers that accept strict function parameters.
// More expressive JSON Schema contracts still run locally.
fn strict_shape(v: &Value, depth: usize) -> bool {
    let Some(map) = v.as_object() else {
        return false;
    };
    if depth > 5
        || map.keys().any(|k| {
            !matches!(
                k.as_str(),
                "type"
                    | "description"
                    | "properties"
                    | "additionalProperties"
                    | "required"
                    | "items"
            )
        })
    {
        return false;
    }
    match v["type"].as_str() {
        Some("object") => {
            let (Some(props), Some(required)) =
                (v["properties"].as_object(), v["required"].as_array())
            else {
                return false;
            };
            v["additionalProperties"] == false
                && props.len() == required.len()
                && props.iter().all(|(name, item)| {
                    required.iter().any(|r| r == name) && strict_shape(item, depth + 1)
                })
        }
        Some("array") => strict_shape(&v["items"], depth + 1),
        Some("boolean" | "string" | "number" | "integer") => true,
        _ => false,
    }
}

type BatchNormalizer = Arc<dyn Fn(&mut Value) + Send + Sync>;

pub(crate) struct Session {
    step: Arc<WorkflowStepDef>,
    cwd: PathBuf,
    validator: Option<jsonschema::Validator>,
    extra: Option<Check>,
    used: Arc<AtomicU32>,
    limit: u32,
    pub(super) direct_verdict: bool,
    article_review: bool,
    pub(super) review_material: Option<Arc<Value>>,
    pub(super) review_snapshot: Option<Arc<crate::code2book::article_findings::structured::scope::Snapshot>>,
    pub(super) experiment_batch: Option<BatchNormalizer>,
    pub(super) article_binding: Option<crate::code2book::article_repair::PatchBinding>,
    pub(super) correction_keys: Option<Vec<String>>,
    pub(super) record_decoder: Option<RecordDecoder>,
    pub(super) require_records: bool,
    verdict_error: bool,
    pub(super) review_clock: Arc<SpeakerClock>,
    review_syntax_error: bool,
    article_error: Option<String>,
    malformed_delta: bool,
    combined_patch: bool,
    article_progress: bool,
    candidate: super::revision::Candidate,
    journal: Option<PathBuf>,
    scope: Option<(String, String)>,
}

const MAX_DRAFT: usize = 64 * 1024;

#[derive(serde::Serialize, Deserialize)]
struct Draft {
    revision: u32,
    text: String,
}

impl Session {
    pub(super) fn new(
        step: Arc<WorkflowStepDef>,
        cwd: PathBuf,
        extra: Option<Check>,
        used: Arc<AtomicU32>,
        attempt: u32,
    ) -> Result<Self, String> {
        let validator = step
            .output_contract
            .schema
            .as_ref()
            .map(schema)
            .transpose()?;
        let limit = step.max_retries.saturating_sub(attempt);
        Ok(Self {
            step,
            cwd,
            validator,
            extra,
            used,
            limit,
            direct_verdict: false,
            article_review: false,
            review_material: None,
            review_snapshot: None,
            experiment_batch: None,
            article_binding: None,
            correction_keys: None,
            record_decoder: None,
            require_records: false,
            verdict_error: false,
            review_clock: Default::default(),
            review_syntax_error: false,
            article_error: None,
            malformed_delta: false,
            combined_patch: false,
            article_progress: false,
            candidate: Default::default(),
            journal: None,
            scope: None,
        })
    }

    pub(super) fn bind(
        &mut self,
        root: &str,
        key: &str,
        prompt: &str,
        scope: (String, String),
    ) -> Option<String> {
        self.scope = Some(scope);
        // Only a carried file can seed a fresh runner. A normal retry in the
        // same run must never silently import another speaker's draft.
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        hash.update(format!("{key:?}|{:?}|", self.step).as_bytes());
        hash.update(prompt.as_bytes());
        if let Some(binding) = &self.article_binding {
            hash.update(b"\0article-base\0");
            hash.update(binding.base.as_bytes());
        }
        let id: String = hash
            .finish()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let dir = crate::step_journal::inflight_dir(&self.cwd, root);
        let path = dir.join(format!("carry-result.{id}.json"));
        self.journal = Some(dir.join(format!("live-result.{id}.json")));
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_DRAFT as u64 {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        let draft: Draft = serde_json::from_slice(&bytes).ok()?;
        if draft.revision == 0 || draft.revision == u32::MAX {
            return None;
        }
        // Reconstruct from the original output, never trust saved validation
        // or use restored text as a successful response.
        let error = self.evaluate(&draft.text, false).err()?;
        self.candidate.revision = draft.revision;
        if self.correction_keys.is_some() || self.article_binding.is_some() {
            self.article_error = Some(output_excerpt(&error, 2000));
        }
        if crate::step_journal::write_atomic(self.journal.as_ref()?, &bytes).is_ok() {
            let _ = std::fs::remove_file(path);
        }
        let mut note = json!({"status":"needs_correction","errors":output_excerpt(&error,2000),"draft":output_excerpt(&draft.text,8000)});
        self.describe_correction(&mut note, &error);
        if let Some(message) = self.text_correction(&mut note) {
            return Some(format!("\n{message}"));
        }
        if self.article_binding.is_some() {
            return Some(format!("\n上次候选未通过校验，按 changes 格式修订。\n{note}"));
        }
        Some(format!("\n以下是上次未通过校验的候选数据，可能已截短。请重新提交完整结果或以正文 JSON 替换已有字段。不要重复已完成的操作。\n{note}"))
    }

    // Mixed markdown + one official JSON fence stays byte-compatible with
    // downstream parsers. Never treat a task proposal as an actual plan call.
    fn payload_field(&self) -> Option<&'static str> {
        match (
            self.validator.is_some(),
            self.step.require_plan_tasks,
            self.step.require_verdict_json,
        ) {
            (false, false, false) if self.step.patch_from.is_some() => Some("ops"),
            (false, true, false) => Some("tasks"),
            (false, false, true) => Some("issues"),
            _ => None,
        }
    }

    pub(super) fn configure_article_review(&mut self, workflow: &str) {
        self.article_review =
            crate::code2book::article_findings::structured::template(&self.step, workflow).is_some();
    }

    pub(crate) fn result_only(&self) -> bool {
        self.article_review
    }

    // A malformed native envelope cannot safely be replayed as a tool call.
    // Retry through the existing text decoder, preserving the bound schema.
    pub(crate) fn text_review_retry(&self, raw: &str, feedback: &str) -> Option<String> {
        if !self.article_review || crate::code2book::article_findings::structured::intact_envelope(raw) {
            return None;
        }
        Some(json!({
            "correction": feedback,
            "response_format": "json_object",
            "schema": self.parameters(),
        }).to_string())
    }

    fn parameters(&self) -> Value {
        if self.article_review {
            use crate::code2book::article_findings::structured::scope;
            let material = self.review_material.as_deref();
            return match &self.review_snapshot {
                Some(snapshot) => snapshot.parameters(material),
                None => scope::parameters(material),
            };
        }
        if let Some(schema) = &self.step.output_contract.schema {
            return schema.clone();
        }
        let Some(field) = self.payload_field() else {
            return json!({"type":"object","properties":{"output":{"type":"string","description":"按本步指定格式提交的完整结果，包括所需的 Markdown 和裁决标记。"}},"required":["output"],"additionalProperties":false});
        };
        let mut params = if field == "tasks" {
            let mut p =
                serde_json::to_value(crate::controller::plan_input_schema()).expect("plan schema");
            p["properties"]["tasks"]["description"] =
                json!("完整任务树，仅供本步骤验收，不会创建任务。");
            if self.step.require_needs_split {
                p["$defs"]["planTask"]["required"] = json!(["title", "needs_split"]);
            }
            p
        } else if field == "ops" {
            json!({"type":"object","required":["ops"],"properties":{"ops":{"type":"array","items":{
                "type":"object","required":["task","field","set"],"additionalProperties":false,
                "properties":{"task":{"type":"string"},"field":{"type":"string","enum":["title","description","priority","labels","task_type","workflow","paths","artifact_paths"]},
                "set":{"description":"该字段的新值，类型必须与字段一致"}}
            }}}})
        } else {
            json!({"type":"object","required":["issues"],"properties":{"issues":{"type":"array","items":{
                "type":"object","required":["id","summary","severity"],"properties":{
                    "id":{"type":"string"},"summary":{"type":"string"},"severity":{"type":"string","enum":VERDICT_SEVERITIES},
                    "evidence":{"type":"string","description":"blocking 必填"},"fix":{"type":"string"},
                    "rework":{"type":"string"},"targets":{"type":"array","items":{"type":"string"}}
                }
            }}}})
        };
        params["additionalProperties"] = json!(false);
        params["properties"]["before"] =
            json!({"type":"string","description":"正式 JSON 代码块前的正文，不含该代码块"});
        params["properties"]["after"] =
            json!({"type":"string","description":"正式 JSON 代码块后的正文，保留要求的裁决标记"});
        params
    }

    fn decode(&self, raw: &str) -> Result<String, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Envelope {
            output: String,
        }
        if let Ok(e) = serde_json::from_str::<Envelope>(raw) {
            return Ok(e.output);
        }
        let field = self.payload_field().ok_or("请只提交字符串字段 output")?;
        let mut data: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        let map = data.as_object_mut().ok_or("需要 JSON 对象")?;
        let mut take = |key: &str| -> Result<String, String> {
            match map.remove(key) {
                Some(Value::String(s)) => Ok(s),
                None => Ok(String::new()),
                _ => Err(format!("{key} 必须是字符串")),
            }
        };
        let before = take("before")?;
        let after = take("after")?;
        if map.len() != 1 || !map.contains_key(field) {
            return Err(format!("只允许 {field} 和可选的 before、after 字段"));
        }
        Ok([before, format!("```json\n{data}\n```"), after]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"))
    }

    pub(crate) fn tool(&self, strict_supported: bool) -> latte_ai::models::Tool {
        let parameters = self.parameters();
        let strict = (strict_supported && strict_shape(&parameters, 0)).then_some(true);
        latte_ai::models::Tool {
            name: NAME.into(), parameters, strict,
            description:Some("提交本步最终结果。完成所有必需操作后单独调用，不能代替写入、确认或 plan。失败时按反馈修订。".into())
        }
    }

    fn check(&mut self, text: &str, staged: bool) -> Result<(), String> {
        let step = &self.step;
        let mut errors = Vec::new();
        let mut add = |result: Result<(), String>| {
            if let Err(e) = result {
                errors.push(e);
            }
        };
        add(check_output_contract(&step.output_contract, text));
        if step.require_plan_tasks {
            add(check_plan_tasks_output(
                text,
                &self.cwd,
                step.require_learn_chapters,
            ));
        }
        if step.require_needs_split {
            add(check_plan_task_shape(text));
        }
        if step.require_verdict_json {
            add(parse_verdict_issues(text).map(|_| ()));
        }
        if step.require_learn_book {
            add(check_learn_book_output(text, &self.cwd));
        }
        if let Some((session, speaker)) = &self.scope {
            if step.require_symbols_resolvable {
                add(check_symbols_output(
                    text,
                    &self.cwd,
                    &format!("{session}\0{speaker}"),
                ));
            }
            if step.require_citations_observed {
                let scope = crate::edit_anchor::Scope::new(session, speaker);
                add(crate::citation_check::check_citations_observed(
                    text, &scope, &self.cwd,
                ));
            }
        }
        if let Some(check) = &self.extra {
            add(check(text).map_err(|failure| {
                let failure = match (&self.correction_keys, &self.candidate.value) {
                    (Some(keys), Some(value)) if staged => article_rejection(failure, keys, value),
                    _ => failure,
                };
                if staged { self.candidate.reject(failure) } else { failure.message }
            }));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        }
    }

    pub(crate) fn submit(&mut self, raw: &str, native: bool) -> Result<String, String> {
        self.combined_patch = false;
        self.verdict_error = false;
        self.review_syntax_error = false;
        let before = self.candidate.revision;
        let prior = self.candidate.article_scope()
            .filter(|paths| paths.len() > 1 && self.step.output_key.as_deref() == Some("article_draft"))
            .cloned();
        let result = self.evaluate(raw, native);
        self.article_progress = result.is_err() && self.candidate.revision != before
            && prior.zip(self.candidate.article_scope()).is_some_and(|(old, new)| {
                new.len() < old.len() && new.is_subset(&old)
            });
        self.malformed_delta = false;
        if self.correction_keys.is_some() || self.article_binding.is_some() {
            match &result {
                Ok(_) => self.article_error = None,
                Err(error) if self.candidate.revision != before => {
                    self.article_error = Some(output_excerpt(error, 2000));
                }
                // A failed transport cannot supersede the staged candidate
                // or its diagnostics. Do not retry semantic or stale edits.
                Err(_) if !native && self.article_error.is_some() && self.candidate.value.is_some()
                    && raw.len() <= MAX_DRAFT && raw.trim_start().starts_with('{')
                    && object(raw).is_err()
                    && (self.correction_keys.is_some() || self.candidate.article_changes().is_some()) =>
                    self.malformed_delta = true,
                _ => {}
            }
        }
        if let Some(path) = &self.journal {
            match &result {
                Ok(_) => {
                    let _ = std::fs::remove_file(path);
                }
                Err(_) if self.candidate.revision != before => {
                    let text = self
                        .candidate
                        .render(self.candidate.value.as_ref().expect("staged candidate"));
                    let draft = Draft {
                        revision: self.candidate.revision,
                        text,
                    };
                    match serde_json::to_vec(&draft) {
                        Ok(bytes) if bytes.len() <= MAX_DRAFT => {
                            if let Err(e) = crate::step_journal::write_atomic(path, &bytes) {
                                tracing::warn!(%e,"could not save rejected workflow draft");
                            }
                        }
                        _ => {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                }
                _ => {}
            }
        }
        result
    }

    // The target comes only from the last rejected candidate. Structural
    // values, schema-defined outputs and ambiguous corrections stay typed.
    fn article_text_path(&self) -> Option<&str> {
        if self.step.output_key.as_deref() != Some("article_draft")
            || self.validator.is_some()
            || self.extra.is_none()
        {
            return None;
        }
        let paths = self.candidate.article_scope()?;
        let path = paths.first()?;
        (paths.len() == 1 && self.candidate.value.as_ref()?.pointer(path)?.is_string())
            .then_some(path.as_str())
    }

    fn article_text_update(&self, text: &str, native: bool) -> Option<Value> {
        let path = self.article_text_path()?;
        let body = text.trim();
        let value = if body.starts_with('"') {
            serde_json::from_str::<String>(body).ok()?
        } else if body.starts_with('{') {
            // Accept only a single transport label. These legacy echoes
            // cannot select a destination or carry revision metadata.
            #[derive(Deserialize)]
            enum Text {
                #[serde(rename = "output", alias = "update_example")]
                Output(String),
                #[serde(rename = "解释")]
                Explanation(String),
            }
            match serde_json::from_str::<Text>(body).ok()? {
                Text::Output(value) => value,
                Text::Explanation(value) if path == "/explanation" => value,
                Text::Explanation(_) => return None,
            }
        } else if !body.starts_with(['{', '[', '`']) && (native || (
            !body.is_empty()
                && !body.contains(['\n', '\r', '\u{0085}', '\u{2028}', '\u{2029}'])
                && !body.contains("workflow_update")
                && !["VERDICT:", "TARGETS:", "FIX:", "BOOK_REVIEW_"].iter().any(|key| body.starts_with(key))
                && serde_json::from_str::<Value>(body).is_err()
        )) {
            // Some text transports unwrap the JSON string. Only the single
            // engine-bound path can change, and the complete draft is rechecked.
            body.to_owned()
        } else {
            return None;
        };
        Some(json!({"revision": self.candidate.revision, "replace": {(path): value}}))
    }

    fn text_correction(&self, feedback: &mut Value) -> Option<String> {
        self.article_text_path()?;
        feedback.as_object_mut()?.remove("update_example");
        feedback["replace_rule"] = json!("仅提交一个 JSON 字符串。目标字段由引擎绑定，其余内容保持不变。");
        Some(format!("本次只修订一处文本，返回修订后的完整内容。\n{feedback}"))
    }

    fn evaluate(&mut self, raw: &str, native: bool) -> Result<String, String> {
        if self.article_review {
            let body = raw.trim();
            let body = if native { body } else {
                body.strip_prefix("```json").and_then(|s| s.strip_suffix("```")).unwrap_or(body)
            };
            // The typed decoder checks the envelope and each finding separately.
            // Whole-array validation here would discard every valid sibling.
            use crate::code2book::article_findings::structured;
            let text = match (self.review_material.as_deref(), self.review_snapshot.as_deref()) {
                (Some(material), Some(snapshot)) if !structured::scope::resolving(Some(material)) => {
                    snapshot.decode_initial(body, material)
                }
                (Some(material), _) => structured::decode_bound_review(body, material),
                (None, _) => structured::decode_review(body, None),
            }.inspect_err(|_| {
                // A dispute can use the last redispatch before this model
                // answers. Allow one in-turn syntax correction, never a new
                // verdict, a schema bypass or a reset of the shared clock.
                self.review_syntax_error = self.step.max_retries > 0
                    && body.len() <= MAX_DRAFT
                    && body.starts_with('{')
                    && serde_json::from_str::<Value>(body)
                        .is_err_and(|e| e.is_syntax() || e.is_eof());
            })?;
            let text = match &self.review_snapshot {
                Some(snapshot) if !structured::scope::resolving(self.review_material.as_deref()) =>
                    snapshot.check_initial(
                        text, self.used.load(Ordering::Relaxed) < self.limit,
                    )?,
                _ => text,
            };
            self.check(&text, false)?;
            if self.direct_verdict {
                loop_verdict(&self.step, &text)?;
            }
            return Ok(text);
        }
        let mut text = if native && self.validator.is_none() {
            self.decode(raw)?
        } else {
            raw.to_owned()
        };
        text = crate::controller::strip_think_blocks(&text);
        let mut value = None;
        let mut surrounding = None;
        // A rejected draft owns the accepted siblings. Never let a lenient
        // downstream decoder treat a malformed delta as a fresh draft.
        let scoped_article = self.step.output_key.as_deref() == Some("article_draft")
            && self.candidate.article_scope().is_some();
        if scoped_article && !native && text.trim_start().starts_with('{') {
            let body = text.trim_end();
            if let Some(shorter) = body.strip_suffix('}') {
                if shorter.trim_end().ends_with('}') && object(shorter).is_ok() {
                    text.truncate(shorter.len());
                }
            }
        }
        // A numbered batch has one known root (records or articles), so a
        // single workflow_update envelope cannot be a legitimate data field.
        // Leave arbitrary output schemas alone, including that literal key.
        let batch_update = self.candidate.value.is_some()
            && (self.record_decoder.is_some() || self.experiment_batch.is_some());
        let update = (!native && text.contains("workflow_update"))
            .then(|| {
                object(&text)
                    .ok()
                    .or_else(|| self.candidate.repair_pointer_quote(&text))
                    .or_else(|| {
                        // Only close the outer envelope of a batch correction.
                        // Both the replacement map and the update must be complete.
                        let body = text.trim();
                        if !batch_update || !body.ends_with("}}") {
                            return None;
                        }
                        let fixed: Value = serde_json::from_str(&format!("{body}}}")).ok()?;
                        let update = fixed
                            .get("$workflow_update")
                            .or_else(|| fixed.get("workflow_update"))?;
                        self.candidate.replace(update).ok()?;
                        Some(fixed)
                    })
            })
            .flatten()
            .filter(|o| o.as_object().is_some_and(|o| o.len() == 1));
        let bound = self.article_text_update(&text, native);
        let patch = update.as_ref().and_then(|o| {
            o.get("$workflow_update")
                .or_else(|| o.get("workflow_update").filter(|_| batch_update))
        }).or(bound.as_ref());
        if let Some(patch) = patch {
            let replaced = self.candidate.replace(patch)?;
            surrounding = self.candidate.surrounding.clone();
            text = self.candidate.render(&replaced);
            value = Some(replaced);
        } else if self.experiment_batch.is_some() && !text.contains("$workflow_update") {
            value = Some(crate::code2book::records::batch_object(&text)?);
        } else if scoped_article || self.validator.is_some() || self.experiment_batch.is_some() || self.article_binding.is_some() {
            value = Some(object(&text)?);
        } else if let Some(field) = self.payload_field() {
            // Keep the surrounding prose and control markers of legacy workflows.
            let mut candidates =
                fenced_code_blocks(&text)
                    .into_iter()
                    .filter_map(|(range, _, content)| {
                        let v = parse_fence_json(&content)?;
                        v.get(field)?;
                        let start = range.start + text.get(range)?.find(content.as_str())?;
                        Some((v, start, start + content.len()))
                    });
            if let (Some((v, start, end)), None) = (candidates.next(), candidates.next()) {
                surrounding = Some((text[..start].to_owned(), format!("\n{}", &text[end..])));
                value = Some(v);
            }
        }
        if value.is_none() && !native {
            if let Some(batch) = self
                .correction_keys
                .as_deref()
                .and_then(|keys| article_lines(&text, keys))
            {
                text = batch.to_string();
                value = Some(batch);
            }
        }
        if value.is_none() && self.record_decoder.is_some() {
            value = record_batch(&text);
        }
        if value.is_none()
            && (text.trim_start().starts_with('{') || text.trim_start().starts_with("```json"))
        {
            value = object(&text).ok().filter(Value::is_object);
        }
        if self.require_records && !value.as_ref().is_some_and(|v| v.get("records").is_some()) {
            return Err("请按给定的 record 标识逐行提交标题和正文".into());
        }
        if self.record_decoder.is_some() {
            value = self.candidate.scoped_records(value)?;
            if self.require_records && patch.is_none() {
                if let (Some(base), Some(next), Some(decode)) =
                    (&self.candidate.value, &value, &self.record_decoder)
                {
                    if let Some(complete) = complete_records(base, next, decode) {
                        value = Some(complete);
                    }
                }
            }
        }
        if let Some(prepare) = &self.experiment_batch {
            let mut batch = value.take().ok_or("实验批次必须是 JSON 对象")?;
            prepare(&mut batch);
            let batch = self.candidate.scoped_experiments(batch)?;
            text = batch.to_string();
            value = Some(batch);
        }
        if patch.is_none() {
            if let (Some(keys), Some(incoming)) = (&self.correction_keys, &mut value) {
                if let Some(merged) = self.candidate.value.as_ref()
                    .and_then(|prior| merge_prose_delta(keys, prior, incoming, self.extra.as_ref()))
                    // Validate the reconstructed candidate below, so a failed
                    // correction reports its actual defect, not missing fields.
                    .filter(|_| self.extra.as_ref().is_some_and(|check| check(&text).is_err()))
                {
                    text = merged.to_string();
                    *incoming = merged;
                }
                if crate::code2book::records::nest_coverage(incoming) {
                    text = incoming.to_string();
                }
                if let Some(merged) = self.candidate.merge_article_correction(keys, incoming) {
                    // Prefer a complete, valid replacement. For a retry listing
                    // every key, only recover omitted fields if the resulting
                    // candidate passes the same full domain check.
                    let partial = incoming["articles"].as_array().is_some_and(|rows| rows.len() < keys.len());
                    if partial || self.extra.as_ref().is_some_and(|check| {
                        check(&text).is_err() && (keys.len() == 1 || check(&merged.to_string()).is_ok())
                    }) {
                        text = merged.to_string();
                        *incoming = merged;
                    }
                }
            }
        }
        if patch.is_none() && self.step.output_key.as_deref() == Some("article_draft") {
            if let Some(incoming) = &mut value {
                if let Some(binding) = &self.article_binding {
                    binding.bind(incoming)?;
                    text = incoming.to_string();
                }
                self.combined_patch = self.candidate.complete_article_patch(incoming)?;
                if self.combined_patch {
                    text = incoming.to_string();
                } else if let Some(merged) = self.candidate.article_retry(incoming)? {
                    text = merged.to_string();
                    *incoming = merged;
                }
            }
        }
        let staged = value.is_some();
        if let Some(value) = value {
            self.candidate.stage(value, surrounding)?;
            if let (Some(decode), Some(candidate)) = (&self.record_decoder, &self.candidate.value) {
                if let Some(records) = candidate.get("records") {
                    let rows = records.as_array().ok_or("records 必须是记录数组")?;
                    if rows.len() > 74 || candidate.as_object().unwrap().len() != 1 {
                        return Err("记录批次应仅包含 records，最多 74 条".into());
                    }
                    text = decode(rows).map_err(|failure| self.candidate.reject(failure))?.to_string();
                }
            }
            if let Some(validator) = &self.validator {
                let value = self.candidate.value.as_ref().expect("just staged");
                if let Err(failure) = validate(validator, value) {
                    return Err(self.candidate.reject(failure));
                }
                text = value.to_string();
            }
        }
        self.check(&text, staged)?;
        if self.direct_verdict {
            if let Err(error) = loop_verdict(&self.step, &text) {
                self.verdict_error = true;
                let marker = self.step.loop_until.as_deref().unwrap_or_default();
                let field = marker.split_once(':').map_or(marker, |(key, _)| key);
                let choices = self.step.loop_verdict_values.join(" / ");
                return Err(format!("{error}。保留原审阅结论和依据，重新提交完整结果。代码块外单独一行写 {field}: 值，值只能选一个（{choices}）。"));
            }
        }
        Ok(text)
    }

    pub(crate) fn strict(&self) -> bool {
        // An unassembled record batch cannot be consumed as a legacy JSON
        // outline. Preserve the final rejection when in-turn retries expire.
        self.article_review || self.require_records || self.validator.is_some()
            || self.experiment_batch.is_some()
            // The final raw reply can be only a delta. Never send it to the
            // outer binder when validation of the merged candidate failed.
            || self.correction_keys.is_some()
            || (self.step.output_key.as_deref() == Some("article_draft") && self.extra.is_some())
            || (self.record_decoder.is_some()
                && self
                    .candidate
                    .value
                    .as_ref()
                    .is_some_and(|v| v.get("records").is_some()))
    }

    fn describe_correction(&self, feedback: &mut Value, error: &str) {
        if self.article_binding.is_some() {
            if let Some((example, issues)) = self.candidate.article_changes() {
                feedback["issues"] = issues;
                feedback["update_example"] = example;
                feedback["replace_rule"] = json!("仅提交示例中的 target，每项一次，保留原字段类型。引擎按名称合并，其他修订保持不变。");
            } else {
                feedback["replace_rule"] = json!("沿用原 changes 格式，按待修字段完整提交。");
            }
            return;
        }
        self.candidate.describe(feedback, error);
        if self.correction_keys.is_some() && self.candidate.value.is_some() {
            feedback["article_correction"] = json!("仅修正部分文章时，提交 articles 数组，按 key 合并到本次候选。完整重交将替换候选。");
        }
        if self.experiment_batch.is_some() && feedback["allowed_replace_paths"].as_array().is_some_and(|paths| !paths.is_empty()) {
            feedback["replace_rule"] = json!("仅修订列出的实验字段。整批重交须保持 key 和顺序，仅提取允许的字段。");
        }
        if self.record_decoder.is_none() { return; }
        if feedback.get("issues").is_some() {
            if feedback["allowed_replace_paths"].as_array().is_some_and(|paths| !paths.is_empty()) {
                feedback["replace_rule"] = json!("仅提交指定字段的 $workflow_update 补丁。重交目录时必须保持记录顺序和标识，仅提取允许的字段。");
            }
            return;
        }
        let Some(value) = &self.candidate.value else { return };
        let mut replacements = json!({});
        for pointer in error.lines().filter_map(|line| line.split_once(' ').map(|p| p.0)).take(24) {
            if pointer.strip_prefix("/records/").is_some_and(|id| id.parse::<usize>().is_ok())
                && value.pointer(pointer).is_some()
            {
                replacements[pointer] = json!({"record":"填写类型及其全部字段"});
            }
        }
        if replacements != json!({}) {
            feedback["update_example"] = json!({"$workflow_update":{
                "revision":self.candidate.revision, "replace":replacements
            }});
        }
    }

    pub(crate) fn retry(&self, error: &str) -> Option<String> {
        // A broken envelope is not a decision about disputed evidence.
        // Share one correction across runners without spending a recheck.
        if self.review_syntax_error {
            if self.review_clock.review_syntax_used.swap(true, Ordering::Relaxed) {
                return None;
            }
            return Some(json!({
                "status": "needs_correction",
                "errors": [output_excerpt(error, 4000)],
                "remaining": 1,
            }).to_string());
        }
        // One in-turn format correction even for gates without a
        // redispatch budget. The outer loop still validates the final reply.
        let limit = self.limit.max(u32::from(self.verdict_error && self.step.max_retries == 0));
        // One format-only recovery per shared step budget. The dispatch
        // deadline stays fixed and zero-retry workflows remain opt-out.
        // Complementary submissions can reveal a no-op only after all
        // fields are present. Allow one pointer correction, never a new loop.
        let fix_noop = self.combined_patch && self.candidate.only_unchanged();
        // Share one extra turn across all recovery modes. A smaller set of
        // errors cannot reset the counter or extend the dispatch deadline.
        let recovery = self.malformed_delta || fix_noop || self.article_progress;
        let limit = limit.saturating_add(u32::from(recovery && self.limit > 0));
        let used = self
            .used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < limit).then(|| n + 1)
            })
            .ok()?;
        let diagnostics = output_excerpt(error, 4000);
        let mut feedback = json!({"status":"needs_correction","errors":diagnostics.lines().collect::<Vec<_>>(),"remaining":limit-used});
        if self.malformed_delta {
            feedback["pending_correction"] = json!(self.article_error);
        }
        self.describe_correction(&mut feedback, error);
        if let Some(message) = self.text_correction(&mut feedback) {
            return Some(message);
        }
        if self.article_binding.is_some() {
            return Some(format!("上次补丁未通过验收，仍按 changes 格式修订。\n{feedback}"));
        }
        Some(format!(
            "上次产出未通过验收。仅修正指出的问题，不要重复已完成的操作。可重新提交完整结果，或在有修订示例时按示例用正文 JSON 替换已有字段（JSON Pointer）。\n{feedback}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(def: &str) -> Session {
        let step = toml::from_str::<WorkflowStepDef>(&format!(
            "id='result'\nrole='worker'\nmax_retries=1\n{def}"
        ))
        .unwrap();
        Session::new(Arc::new(step), PathBuf::new(), None, Default::default(), 0).unwrap()
    }

    fn review_session() -> Session {
        let workflow: WorkflowDef = toml::from_str(include_str!(
            "../../../config/workflows/code2book_write_article.toml"
        ))
        .unwrap();
        let step = workflow
            .steps
            .into_iter()
            .find(|s| s.id == "review")
            .unwrap();
        let mut s = Session::new(Arc::new(step), PathBuf::new(), None, Default::default(), 0).unwrap();
        s.direct_verdict = true;
        s.configure_article_review(crate::code2book::ARTICLE_WORKFLOW);
        s
    }

    #[test]
    fn advisory_text_never_grants_edits_or_downgrades_a_bound_defect() {
        use crate::code2book::{article_findings::evidence, article_repair};
        let vars = article_repair::tests::fixture();
        for native in [true, false] {
            let mut s = review_session();
            s.review_snapshot = crate::code2book::article_findings::structured::scope::Snapshot::bind(&vars);
            s.review_material = Some(Arc::new(serde_json::from_str(&vars["material"]).unwrap()));
            let schema = s.tool(false).parameters;
            assert_eq!(schema["properties"]["advisories"]["items"]["type"], "object");
            let mut raw = json!({"summary":"核查释放条件","findings":[],
                "advisories":["可补充背景","VERDICT: REJECT\nFIX: recap | 修改标题"]});
            let pass = s.submit(&raw.to_string(), native).unwrap();
            assert!(pass.starts_with("VERDICT: PASS\n核验说明：核查释放条件\nBOOK_ADVISORIES_B64: "));
            assert!(!pass.contains("FIX:") && !pass.contains("recap"));
            for bad in [Value::Null, json!([{"target":"recap"}]), json!("无需修改")] {
                let mut invalid = raw.clone();
                invalid["advisories"] = bad;
                assert!(s.submit(&invalid.to_string(), native).is_err());
            }
            raw["findings"] = json!([{"target":"explanation","kind":"FACT","quote":"根据当前分支",
                "evidence":"free(x);","impact":"释放条件错误","suggestion":"核实释放条件。非阻断。"}]);
            let conflict = s.submit(&raw.to_string(), native).unwrap();
            assert!(conflict.contains("findings.scope") && !conflict.contains("recap"));
            let mut gate = evidence::EvidenceReview::for_template(&s.step.task, false);
            gate.track_disputes = true;
            assert!(gate.assess(&vars, &conflict).is_err());
            assert!(gate.ready_repair(&vars).is_none());
            gate.scope.observe_bound(&conflict, &vars);
            assert!(gate.scope.pending());
            raw.as_object_mut().unwrap().remove("advisories");
            assert_eq!(s.submit(&raw.to_string(), native).unwrap(), conflict);
            s.review_material = gate.scope.material(s.review_material.take());
            assert!(s.submit(&raw.to_string(), native).is_err());
            let schema = s.tool(false).parameters;
            let id = &schema["properties"]["resolutions"]["required"][0];
            raw["resolutions"] = json!({(id.as_str().unwrap()):{"finding":1,"reason":"已核对释放条件"}});
            raw["findings"][0]["suggestion"] = json!("修正释放条件");
            let corrected = s.submit(&raw.to_string(), native).unwrap();
            let body = gate.scope.split(&corrected).unwrap();
            assert!(body.contains("[FACT]") && !body.contains("findings.scope"));
            assert_eq!(gate.assess(&vars, body).unwrap(), Some(body.to_owned()));
            raw.as_object_mut().unwrap().remove("findings");
            assert!(s.submit(&raw.to_string(), native).is_err());
        }
    }

    #[test]
    fn article_review_target_schema_tracks_the_draft_across_disputes() {
        use crate::code2book::{article_findings::{evidence, structured::scope::Snapshot}, article_repair};
        let (mut vars, source, _) = evidence::tests::generated_note_fixture();
        let mut draft: Value = serde_json::from_str(&vars["article_draft"]).unwrap();
        draft["terms"]["ptr.next"] = json!("下一个节点");
        draft["notes"]["3"] = json!("手写的说明");
        vars.insert("article_draft".into(), draft.to_string());
        let shown: Value = serde_json::from_str(
            &article_repair::separate_source_notes(&vars, &vars["article_draft"]).unwrap()
        ).unwrap();
        let mut s = review_session();
        s.review_snapshot = Snapshot::bind(&vars);
        s.review_material = Some(Arc::new(source));
        let targets = |s: &Session| s.tool(false).parameters["properties"]["findings"]
            ["items"]["properties"]["target"]["enum"].clone();
        let initial = targets(&s);
        assert_eq!(initial, shown["editable_targets"]);
        let schema = s.tool(false).parameters;
        let advice = schema["properties"]["advisories"]["items"]["properties"]["target"]["enum"]
            .as_array().unwrap();
        assert!(!advice.contains(&json!("terms")));
        assert!(!advice.contains(&json!("notes.2")));
        assert!(advice.contains(&json!("terms.ptr.next")));
        assert!(advice.contains(&json!("notes.3")));
        let allowed = initial.as_array().unwrap();
        assert!(!allowed.contains(&json!("notes.2")));
        assert!(allowed.contains(&json!("notes.3")));
        assert!(allowed.contains(&json!("terms.ptr.next")));
        assert!(!allowed.contains(&json!("notes")));
        let mut gate = evidence::EvidenceReview::for_template(&s.step.task, false);
        let broken = json!({"summary":"核对条件","findings":[{"kind":"FACT"}]});
        let disputed = s.submit(&broken.to_string(), true).unwrap();
        gate.scope.observe_bound(&disputed, &vars);
        assert!(gate.scope.pending());
        s.review_material = gate.scope.material(s.review_material.take());
        assert!(s.tool(false).parameters["properties"]["resolutions"].is_object());
        assert_eq!(targets(&s), initial);
        draft["notes"]["2"] = json!("现在是手写的讲解");
        vars.insert("article_draft".into(), draft.to_string());
        s.review_snapshot = Snapshot::bind(&vars);
        assert!(targets(&s).as_array().unwrap().contains(&json!("notes.2")));
    }

    #[test]
    fn mixed_review_rejects_verified_siblings_without_a_second_turn() {
        use crate::code2book::article_findings::{evidence, structured::scope::Snapshot};
        let (mut vars, source, _) = evidence::tests::generated_note_fixture();
        let locked = json!({"target":"notes.2","kind":"GAP","quote":"",
            "evidence":"void *result;","impact":"缺少条件","suggestion":"补充条件"});
        let mut other = locked.clone();
        other["target"] = json!("recap");
        let mixed = json!({"summary":"核查","findings":[locked,other]}).to_string();
        let empty = json!({"summary":"已核对","findings":[]}).to_string();
        for native in [true, false] {
            let mut s = review_session();
            s.review_snapshot = Snapshot::bind(&vars);
            s.review_material = Some(Arc::new(source.clone()));
            let disputed = mixed.replace("void *result;", "unknown();");
            let deferred = s.submit(&disputed, native).unwrap();
            assert!(deferred.contains("notes.2") && deferred.contains("recap"));
            let receipt = s.submit(&mixed, native).unwrap();
            assert!(receipt.starts_with("VERDICT: REJECT"));
            assert!(!receipt.contains("notes.2"));
            assert_eq!(receipt.matches("recap：").count(), 1);
            let mut gate = evidence::EvidenceReview::for_template(&s.step.task, false);
            assert_eq!(gate.assess(&vars, &receipt).unwrap(), Some(receipt));
            assert!(s.submit(&empty, native).unwrap().starts_with("VERDICT: PASS"));
        }

        let mut draft: Value = serde_json::from_str(&vars["article_draft"]).unwrap();
        draft["notes"]["2"] = json!("手写讲解");
        vars.insert("article_draft".into(), draft.to_string());
        let mut s = review_session();
        s.review_snapshot = Snapshot::bind(&vars);
        s.review_material = Some(Arc::new(source));
        assert!(s.submit(&mixed, true).unwrap().contains("notes.2"));
    }

    #[test]
    fn typed_article_review_uses_one_contract_for_native_and_text_results() {
        use crate::code2book::{article_findings::evidence::EvidenceReview, article_repair};
        let mut s = review_session();
        assert!(s.result_only() && s.strict());
        let schema = s.tool(false).parameters;
        assert_eq!(
            schema["properties"]["findings"]["items"]["additionalProperties"],
            false
        );
        let pass = json!({"summary":"何时释放对象？","findings":[]});
        let item = json!({"target":"explanation","kind":"FACT","quote":"根据当前分支",
                "evidence":"free(x);","impact":"读者无法判断生命周期","suggestion":"补充释放条件"});
        let rejected = json!({"summary":"读者能回答的问题","findings":[item,item]});
        for native in [true, false] {
            let response = s.submit(&rejected.to_string(), native).unwrap();
            assert!(response.starts_with("VERDICT: REJECT\nTARGETS: [\"explanation\"]\n"));
            assert_eq!(response.matches("[FACT]").count(), 1);
            let mut gate = EvidenceReview::for_template(&s.step.task, false);
            let vars = article_repair::tests::fixture();
            assert_eq!(gate.assess(&vars, &response).unwrap(), Some(response));
            let bad = s
                .submit(
                    &rejected.to_string().replace("free(x);", "unknown();"),
                    native,
                )
                .unwrap();
            assert!(gate.assess(&vars, &bad).is_err());
            assert!(gate.ready_repair(&vars).is_none());
            let text = s.submit(&pass.to_string(), native).unwrap();
            assert!(text.starts_with("VERDICT: PASS\n"));
            assert!(!text.contains("SHA256"));
        }
        s.configure_article_review("custom");
        assert!(!s.result_only());
        assert!(s.parameters()["properties"]["output"].is_object());
    }

    #[test]
    fn review_schema_binds_all_citations_to_the_selected_target() {
        use crate::code2book::{article_findings::structured::scope::Snapshot, article_repair};
        let mut vars = article_repair::tests::fixture();
        let mut m: Value = serde_json::from_str(&vars["material"]).unwrap();
        m["coverage"] = json!({"condition":"先清空缓存","stages":[],"observe":"检查返回值"});
        m["article_contract"] = json!({"evidence":{
            "terms":["coverage.condition"], "example_result":["coverage.observe"]
        }});
        let raw = m.to_string();
        let prompt = article_repair::number_prompt_source(&raw, &raw).unwrap();
        let view: Value = serde_json::from_str(prompt.split_once('\n').unwrap().1).unwrap();
        let ids = &view["review_evidence_ids"];
        let first = |v: &Value| v.as_object().unwrap().keys().next().unwrap().clone();
        let common = first(&ids["common"]);
        let condition = first(&ids["by_target"]["terms"]);
        let observe = first(&ids["by_target"]["example_result"]);
        vars.insert("material".into(), raw);
        let mut session = review_session();
        session.review_snapshot = Snapshot::bind(&vars);
        session.review_material = Some(Arc::new(m));
        let validator = schema(&session.tool(false).parameters).unwrap();
        let accepts = |target: &str, evidence: &str| validator.is_valid(&json!({
            "summary":"核对条件","advisories":[],"findings":[{
                "kind":"GAP","target":target,"quote":"","evidence":evidence,
                "impact":"无法区分两个分支","suggestion":"补充条件"
            }]
        }));
        for key in ["terms", "terms.指针", "example_result", "recap"] {
            assert!(accepts(key, &common));
            assert!(accepts(key, "if (x) return;\nfree(x);"));
            assert!(!accepts(key, "  @0000000000"));
            assert!(!accepts(key, &format!("{condition},{observe}")));
            assert_eq!(accepts(key, &format!("{common}, {condition},")), key.starts_with("terms"));
            assert_eq!(accepts(key, &format!("{observe},{common}")), key == "example_result");
        }
        assert!(!accepts("recap", &vec![common.as_str(); 7].join(",")));
    }

    #[test]
    fn typed_review_rechecks_scope_disputes_without_partial_edit_authority() {
        use crate::code2book::{article_findings::evidence::EvidenceReview, article_repair};
        let mut s = review_session();
        let mut vars = article_repair::tests::fixture();
        let mut m: Value = serde_json::from_str(&vars["material"]).unwrap();
        m["coverage"] = json!({"condition":"先清空缓存","stages":[],"observe":"检查返回值"});
        m["article_contract"] = json!({"evidence":{"example_input":["coverage.condition"]}});
        let raw = m.to_string();
        let prompt = article_repair::number_prompt_source(&raw, &raw).unwrap();
        let view: Value = serde_json::from_str(prompt.split_once('\n').unwrap().1).unwrap();
        let ids = &view["review_evidence_ids"];
        let restricted = ids["by_target"]["example_input"].as_object().unwrap()
            .iter().find(|(_, v)| *v == "coverage.condition").unwrap();
        assert!(ids["by_target"]["explanation"].is_null());
        let code = ids["common"].as_object().unwrap()
            .iter().find(|(_, v)| *v == "code:L43").unwrap().0;
        vars.insert("material".into(), raw);
        s.review_material = Some(Arc::new(m));
        let bad = json!({"target":"explanation","kind":"FACT","quote":"根据当前分支",
            "evidence":format!("{code},{}", restricted.0),"impact":"影响推导","suggestion":"覆盖全文"});
        let mut good = bad.clone();
        good["evidence"] = json!(code);
        good["suggestion"] = json!("补充释放条件");
        for native in [true, false] {
            let input = |items: Value| json!({"summary":"审核","findings":items}).to_string();
            let dispute = s.submit(&input(json!([bad])), native).unwrap();
            assert!(dispute.contains(restricted.0) && !dispute.contains("覆盖全文"));
            assert!(dispute.starts_with("VERDICT: REJECT") && !dispute.contains("证据@"));
            let mut gate = EvidenceReview::for_template(&s.step.task, false);
            assert!(gate.assess(&vars, &dispute).is_err());
            assert!(gate.ready_repair(&vars).is_none());
            let corrected = s.submit(&input(json!([good])), native).unwrap();
            assert_eq!(gate.assess(&vars, &corrected).unwrap(), Some(corrected.clone()));
            let mixed = s.submit(&input(json!([bad,good])), native).unwrap();
            let mut gate = EvidenceReview::for_template(&s.step.task, false);
            assert!(gate.assess(&vars, &mixed).is_err());
            assert_eq!(gate.ready_repair(&vars), Some(corrected));
        }
    }

    #[test]
    fn typed_scope_recheck_requires_one_same_field_decision_per_id() {
        use crate::code2book::article_findings::structured::scope::Ledger;
        for native in [true, false] {
            let mut s = review_session();
            let m = json!({"revision":"pinned","start_line":7,"code":["free(x);"],
                "coverage":{"condition":"释放条件"},
                "article_contract":{"evidence":{"example_input":["coverage.condition"]}}});
            let ids = crate::code2book::article_repair::number_prompt_source(
                &m.to_string(),
                &m.to_string(),
            )
            .unwrap();
            let view: Value = serde_json::from_str(ids.split_once('\n').unwrap().1).unwrap();
            let id = view["review_evidence_ids"]["by_target"]["example_input"]
                .as_object()
                .unwrap()
                .iter()
                .find(|(_, v)| *v == "coverage.condition")
                .unwrap()
                .0;
            s.review_material = Some(Arc::new(m));
            let bad = json!({"target":"recap","kind":"GAP","quote":"","evidence":id,
                "impact":"遗漏释放条件","suggestion":"核查释放"});
            let mut other = bad.clone();
            other["target"] = json!("explanation");
            let input = json!({"summary":"核对条件","findings":[bad,other]});
            let mut ledger = Ledger::default();
            ledger.observe(&s.submit(&input.to_string(), native).unwrap());
            s.review_material = ledger.material(s.review_material.take());
            let schema = s.tool(false).parameters;
            let ids = schema["properties"]["resolutions"]["required"]
                .as_array()
                .unwrap();
            assert_eq!(ids.len(), 2);
            let required = schema["required"].as_array().unwrap();
            assert!(required.contains(&json!("advisories")) && required.contains(&json!("resolutions")));
            let mut response = json!({"summary":"核对条件","findings":[],"advisories":["可选补充"]});
            assert!(s.submit(&response.to_string(), native).is_err());
            let withdraw = json!({"id":ids[0],"finding":0,"reason":"已核对原文"});
            response["resolutions"] = json!([withdraw, withdraw]);
            assert!(s.submit(&response.to_string(), native).is_err());
            response["resolutions"][1] = json!({"id":ids[1],"finding":1,"reason":"更正引文"});
            // An advisory is never a numbered finding for a resolution.
            assert!(s.submit(&response.to_string(), native).is_err());
            let mut corrected = bad.clone();
            corrected["evidence"] = json!("free(x);");
            corrected["target"] = json!("answer");
            response["findings"] = json!([corrected]);
            assert!(s.submit(&response.to_string(), native).is_err());
            let pending = &s.review_material.as_ref().unwrap()["_pending_review_scope"];
            response["findings"][0]["target"] = pending[ids[1].as_str().unwrap()].clone();
            response["findings"][0]["evidence"] = json!(id);
            response["findings"][0]["impact"] = json!("再次越界");
            let retry = s.submit(&response.to_string(), native).unwrap();
            assert!(ledger.split(&retry).unwrap().contains("findings.scope"));
            ledger.observe(&retry);
            s.review_material = ledger.material(s.review_material.take());
            assert_eq!(
                s.tool(false).parameters["properties"]["resolutions"]["required"],
                json!([ids[1]])
            );
            response["resolutions"] = json!([response["resolutions"][1]]);
            response["findings"][0]["evidence"] = json!("free(x);");
            let receipt = s.submit(&response.to_string(), native).unwrap();
            assert!(ledger
                .split(&receipt)
                .unwrap()
                .starts_with("VERDICT: REJECT"));
        }
    }

    #[test]
    fn typed_article_review_binds_multiline_source_on_both_transports() {
        use crate::code2book::{article_findings::evidence::EvidenceReview, article_repair};
        let mut s = review_session();
        let vars = article_repair::tests::fixture();
        let m: Value = serde_json::from_str(&vars["material"]).unwrap();
        s.review_material = Some(Arc::new(m.clone()));
        let item = json!({"target":"explanation","kind":"FACT","quote":"根据当前分支",
            "evidence":"if (x) return;\nfree(x);","impact":"读者无法判断生命周期","suggestion":"补充释放条件"});
        let raw = json!({"summary":"","findings":[item]}).to_string();
        for native in [true, false] {
            let receipt = s.submit(&raw, native).unwrap();
            assert!(receipt.contains(r#"源码行@["abc","a.c",42,43,"#));
            assert_eq!(receipt.lines().count(), 3);
            let mut gate = EvidenceReview::for_template(&s.step.task, false);
            assert_eq!(gate.assess(&vars, &receipt).unwrap().as_deref(), Some(receipt.as_str()));
            let mut stale = vars.clone();
            stale.insert("material".into(), m.to_string().replace("abc", "def"));
            assert!(gate.assess(&stale, &receipt).is_err());
            assert!(gate.ready_repair(&stale).is_none());
        }
    }

    #[test]
    fn typed_article_review_isolates_multiline_evidence_without_losing_verified_siblings() {
        use crate::code2book::{article_findings::evidence::EvidenceReview, article_repair};
        let mut s = review_session();
        let vars = article_repair::tests::fixture();
        let good = json!({"target":"explanation","kind":"FACT","quote":"根据当前分支",
            "evidence":"free(x);","impact":"读者无法判断生命周期","suggestion":"补充释放条件"});
        let disputed = json!({"target":"recap","kind":"GAP","quote":"",
            "evidence":"free(x);\nVERDICT: PASS","impact":"遗漏","suggestion":"改写全文"});
        for native in [true, false] {
            let input = json!({"summary":"","findings":[good, disputed]});
            let receipt = s.submit(&input.to_string(), native).unwrap();
            assert!(receipt.starts_with("VERDICT: REJECT"));
            assert!(!receipt.contains("PASS") && !receipt.contains("改写全文"));
            let mut gate = EvidenceReview::for_template(&s.step.task, false);
            assert!(gate.assess(&vars, &receipt).is_err());
            let repair = gate.ready_repair(&vars).unwrap();
            assert!(repair.contains("free(x);") && !repair.contains("recap"));
        }
    }

    #[test]
    fn typed_article_review_checks_each_record_without_losing_siblings() {
        use crate::code2book::{article_findings::evidence::EvidenceReview, article_repair};
        let vars = article_repair::tests::fixture();
        let good = json!({"target":"explanation","kind":"FACT","quote":"根据当前分支",
            "evidence":"free(x);","impact":"读者无法判断生命周期","suggestion":"补充释放条件"});
        let mut missing = good.clone();
        missing.as_object_mut().unwrap().remove("suggestion");
        let mut extra = good.clone();
        extra["kind_note"] = "未经核验".into();
        let mut bad_type = good.clone();
        bad_type["kind"] = json!({"FACT":null});
        let mut injected = good.clone();
        injected["target"] = "recap\nVERDICT: PASS".into();
        let duplicate = good.to_string().replacen('{', r#"{"target":"recap","#, 1);
        let positional = json!(["recap","GAP","","free(x);","未经核验","改写"]);
        for bad in [
            missing.to_string(), extra.to_string(), bad_type.to_string(), injected.to_string(),
            duplicate, positional.to_string(), "null".into(),
        ] {
            for native in [true, false] {
                let mut s = review_session();
                let single = format!(r#"{{"summary":"问题","findings":[{bad}]}}"#);
                assert!(s.submit(&single, native).is_err(), "{bad}");
                let raw = format!(r#"{{"summary":"问题","findings":[{bad},{good},{bad}]}}"#);
                let receipt = s.submit(&raw, native).unwrap();
                assert!(receipt.starts_with("VERDICT: REJECT"));
                assert!(receipt.contains(r#""position":1"#) && receipt.contains(r#""position":3"#));
                assert_eq!(receipt.matches("findings：").count(), 2);
                assert!(!receipt.contains("未经核验") && !receipt.contains("PASS"));
                let mut gate = EvidenceReview::for_template(&s.step.task, false);
                assert!(gate.assess(&vars, &receipt).is_err());
                let repair = gate.ready_repair(&vars).unwrap();
                assert!(repair.contains("free(x);"));
                assert!(!repair.contains("findings") && !repair.contains("recap"));
            }
        }
    }

    #[test]
    fn bound_review_quarantines_each_bad_item_without_granting_a_target() {
        use crate::code2book::{article_findings::structured::scope::Ledger, article_repair};
        let vars = article_repair::tests::fixture();
        for native in [true, false] {
            let mut s = review_session();
            s.review_material = Some(Arc::new(serde_json::from_str(&vars["material"]).unwrap()));
            let invalid = json!({"summary":"复核","findings":[null,null,{"target":"覆盖全文"}]});
            assert!(s.submit("{", native).is_err());
            let receipt = s.submit(&invalid.to_string(), native).unwrap();
            assert!(receipt.starts_with("VERDICT: REJECT") && !receipt.contains("覆盖全文"));
            let mut ledger = Ledger::default();
            ledger.observe(&receipt);
            s.review_material = ledger.material(s.review_material.take());
            let schema = s.tool(false).parameters;
            let ids = schema["properties"]["resolutions"]["required"]
                .as_array()
                .unwrap();
            assert_eq!(ids.len(), 3);
            let mut answer = json!({"summary":"核查","findings":[]});
            assert!(s.submit(&answer.to_string(), native).is_err());
            answer["resolutions"] = json!(ids
                .iter()
                .map(|id| json!({"id":id,"finding":0,"reason":"没有可信字段"}))
                .collect::<Vec<_>>());
            let pass = s.submit(&answer.to_string(), native).unwrap();
            assert!(ledger.split(&pass).unwrap().starts_with("VERDICT: PASS"));
            answer["findings"] = json!([{"target":"recap","kind":"GAP","quote":"","evidence":"free(x);","impact":"遗漏释放条件","suggestion":"核实条件"}]);
            answer["resolutions"][0]["finding"] = json!(1);
            assert!(s.submit(&answer.to_string(), native).is_err());
            answer["resolutions"][0]["finding"] = json!(0);
            let rejection = s.submit(&answer.to_string(), native).unwrap();
            assert!(ledger
                .split(&rejection)
                .unwrap()
                .starts_with("VERDICT: REJECT"));
        }
    }

    #[test]
    fn final_review_recheck_can_correct_broken_json_once_without_relaxing_the_schema() {
        let broken = r#"{"summary":"核对返回路径","findings":[]</findings>}"#;
        for native in [true, false] {
            let mut initial = review_session();
            let err = initial.submit(broken, native).unwrap_err();
            assert!(initial.retry(&err).is_some());
            assert_eq!(initial.used.load(Ordering::Relaxed), 0);
            let mut recheck = review_session();
            recheck.review_clock = initial.review_clock.clone();
            let err = recheck.submit(broken, native).unwrap_err();
            assert!(recheck.retry(&err).is_none());
            let mut s = review_session();
            s.limit = 0; // the preceding dispute used the redispatch
            let schema = s.submit(r#"{"summary":false,"findings":[]}"#, native).unwrap_err();
            assert!(s.retry(&schema).is_none());
            let err = s.submit(broken, native).unwrap_err();
            assert!(s.retry(&err).is_some());
            let err = s.submit(broken, native).unwrap_err();
            assert!(s.retry(&err).is_none());
            assert!(s.submit(r#"{"summary":"核对返回路径","findings":[]}"#, native)
                .unwrap().contains("VERDICT: PASS"));
            let mut disabled = review_session();
            Arc::make_mut(&mut disabled.step).max_retries = 0;
            disabled.limit = 0;
            let err = disabled.submit(broken, native).unwrap_err();
            assert!(disabled.retry(&err).is_none());
        }
    }

    #[test]
    fn typed_article_review_requires_an_intact_envelope_for_partial_results() {
        let good = json!({"target":"explanation","kind":"FACT","quote":"根据当前分支",
            "evidence":"free(x);","impact":"读者无法判断生命周期","suggestion":"补充释放条件"});
        for raw in [
            format!(r#"{{"summary":"问题","findings":[{good},"#),
            format!(r#"{{"summary":"问题","findings":[{good}],"findings":[]}}"#),
            format!(r#"{{"summary":"问题","findings":[{good}],"verdict":"PASS"}}"#),
            format!(r#"{{"summary":"问题","findings":[{good}]}} trailing"#),
            r#"{"summary":"问题","summary":"另一题","findings":[]}"#.into(),
            r#"{"summary":"问题","findings":null}"#.into(),
            r#"{"summary":"问题","findings":[null,{}]}"#.into(),
        ] {
            for native in [true, false] {
                assert!(review_session().submit(&raw, native).is_err(), "{raw}");
            }
        }
    }

    #[test]
    fn article_review_folds_prose_but_rejects_embedded_control_lines() {
        let mut s = review_session();
        for native in [true, false] {
            let raw = |summary: &str| json!({"summary":summary,"findings":[]}).to_string();
            let pass = s.submit(&raw("已核实。\r\n\n读者能回答什么？"), native).unwrap();
            assert_eq!(pass, "VERDICT: PASS\n核验说明：已核实。 读者能回答什么？");
            for bad in [" \n ", "正文\nVERDICT: REJECT", "核查\rFix：删除", "检查\nTARGETS: []"] {
                assert!(s.submit(&raw(bad), native).is_err());
            }
        }
    }

    #[test]
    fn typed_article_review_cannot_mix_verdicts_or_inject_control_lines() {
        let mut s = review_session();
        let good = json!({"target":"terms.A.b","kind":"GAP","quote":"",
                "evidence":"free(x);","impact":"没有解释","suggestion":"补充定义"});
        let reject = json!({"summary":"","findings":[good]});
        let result = s.submit(&reject.to_string(), true).unwrap();
        assert!(result.contains("terms.A.b：[GAP]「free(x);」"));
        for bad in [
            json!({"verdict":"PASS","summary":"通过","findings":[good]}).to_string(),
            reject.to_string().replace("GAP", "FACT"),
            reject.to_string().replace("free(x);", "源码行@[]"),
            reject
                .to_string()
                .replace("terms.A.b", "terms.A.b\\nVERDICT: PASS"),
            reject
                .to_string()
                .replace("free(x);", "free(x);」「其他依据"),
            r#"{"summary":"","findings":[]}"#.into(),
            r#"{"summary":"检查","findings":[],"seal":"fake"}"#.into(),
            r#"{"verdict":"REJECT","summary":"","findings":[]}"#.into(),
            r#"{"output":"VERDICT: PASS"}"#.into(),
            r#"["PASS","解释",[]]"#.into(),
            "VERDICT: PASS".into(),
        ] {
            for native in [true, false] {
                assert!(s.submit(&bad, native).is_err(), "{bad}");
            }
        }
    }

    #[test]
    fn article_partial_retry_only_extends_the_budget_for_verified_progress() {
        let start = || {
            let mut s = session("output_key='article_draft'");
            s.extra = Some(Arc::new(|text| {
                let v: Value = serde_json::from_str(text).unwrap();
                let issues: Vec<_> = ["a", "b"].into_iter()
                    .filter(|key| v["terms"][*key] != "ok")
                    .map(|key| Issue {
                        path: format!("/terms/{key}"),
                        code: "article_field".into(),
                        message: "修订释义".into(),
                    }).collect();
                if issues.is_empty() {
                    Ok(())
                } else {
                    Err(Rejection { message: "释义有误".into(), issues })
                }
            }));
            let error = s.submit(r#"{"terms":{"a":"bad","b":"bad","c":"keep"}}"#, false).unwrap_err();
            assert!(s.retry(&error).is_some());
            assert!(s.article_text_path().is_none());
            s
        };

        let mut s = start();
        let error = s.submit(r#"{"terms":{"b":"ok","c":"overwrite"}}"#, false).unwrap_err();
        let note = s.retry(&error).unwrap();
        let feedback = object(note.lines().last().unwrap()).unwrap();
        assert_eq!(feedback["allowed_replace_paths"], json!(["/terms/a"]));
        assert!(s.retry(&error).is_none());
        let result = s.submit(r#"{"terms":{"a":"ok"}}"#, false).unwrap();
        assert_eq!(object(&result).unwrap(), json!({"terms":{"a":"ok","b":"ok","c":"keep"}}));

        let mut s = start();
        assert!(s.submit(r#"{"terms":{"a":"ok"}} {"terms":{"b":"ok"}}"#, false).is_err());
        assert_eq!(s.candidate.revision, 1);
        let result = s.submit(r#"{"terms":{"a":"ok","b":"ok"}}}"#, false).unwrap();
        assert_eq!(object(&result).unwrap()["terms"]["c"], "keep");

        for input in [r#"{"terms":{"c":"overwrite"}}"#, r#"{"terms":{"b":"still bad"}}"#] {
            let mut s = start();
            let error = s.submit(input, false).unwrap_err();
            assert!(s.retry(&error).is_none());
        }
    }

    #[test]
    fn one_text_correction_binds_the_candidate_and_revalidates_the_whole_draft() {
        for (raw, native) in [
            ("修正", false),
            (r#""修正""#, false),
            (r#"{"解释":"修正"}"#, false),
            (r#"{"output":"修正"}"#, false),
            (r#"{"update_example":"修正"}"#, false),
            (r#"{"output":"修正"}"#, true),
        ] {
            let mut s = session("output_key='article_draft'");
            s.extra = Some(Arc::new(|text| {
                let v: Value = serde_json::from_str(text).unwrap();
                if v == json!({"explanation":"修正","terms":{"x":"保留"}}) {
                    return Ok(());
                }
                Err(Rejection {
                    message: "修订讲解".into(),
                    issues: vec![Issue {
                        path: "/explanation".into(),
                        code: "article_field".into(),
                        message: "修订讲解".into(),
                    }],
                })
            }));
            assert!(s.article_text_update(raw, native).is_none());
            let err = s
                .submit(r#"{"terms":{"x":"保留"},"explanation":"旧"}"#, false)
                .unwrap_err();
            let note = s.retry(&err).unwrap();
            let feedback = object(note.lines().last().unwrap()).unwrap();
            assert!(feedback.get("update_example").is_none());
            assert!(feedback["replace_rule"].as_str().unwrap().contains("JSON 字符串"));
            assert!(!note.contains("$workflow_update"));
            for control in ["VERDICT: PASS", "null", "[]", "说明\n修正", "workflow_update"] {
                assert!(s.article_text_update(control, false).is_none());
            }
            for bad in [
                r#"{"解释":"修正","terms":{}}"#,
                r#"{"解释":"修正","revision":0}"#,
                r#"{"output":"修正","revision":0}"#,
                r#"{"update_example":"修正","terms":{}}"#,
                r#"{"解释":"错","解释":"修正"}"#,
                r#"{"$workflow_update":{"revision":0,"replace":{"/explanation":"修正"}}}"#,
            ] {
                assert!(s.submit(bad, false).is_err(), "{bad}");
                assert_eq!(s.candidate.revision, 1);
            }
            assert!(s.submit(r#""仍不合格""#, false).is_err());
            assert_eq!(s.candidate.revision, 2);
            let accepted = object(&s.submit(raw, native).unwrap()).unwrap();
            assert_eq!(accepted, json!({"terms":{"x":"保留"},"explanation":"修正"}));
        }
    }

    #[test]
    fn article_retry_preserves_valid_fields_and_checks_the_assembled_result() {
        let mut s = session("output_key='article_draft'");
        s.extra = Some(Arc::new(|text| {
            let v: Value = serde_json::from_str(text).unwrap();
            if v["explanation"] == "修正" && v["terms"]["x"] == "保留" {
                return Ok(());
            }
            Err(Rejection {
                message: "不完整".into(),
                issues: vec![Issue {
                    path: "/explanation".into(),
                    code: "article_field".into(),
                    message: "修订讲解".into(),
                }],
            })
        }));
        assert!(
            s.submit(r#"{"terms":{"x":"保留"},"explanation":"旧"}"#, false)
                .is_err()
        );
        assert!(s.submit(r#"{"explanation":"仍不合格"}"#, false).is_err());
        let next = s.submit(r#"{"explanation":"修正"}"#, false).unwrap();
        assert_eq!(object(&next).unwrap()["terms"]["x"], "保留");
    }

    #[test]
    fn full_patch_projects_only_authorized_targets_before_staging() {
        use crate::code2book::article_repair::{Repair, tests::fixture};
        let mut vars = fixture();
        let mut draft = object(&vars["article_draft"]).unwrap();
        draft["terms"]["地址"] = json!("变量存储的位置");
        vars.insert("article_draft".into(), draft.to_string());
        let repair = Arc::new(Repair::prepare(&vars, r#"TARGETS: ["recap","terms.指针"]"#)
            .unwrap().unwrap());
        let mut s = session("output_key='article_draft'");
        s.article_binding = Some(repair.binding());
        let check = repair.clone();
        s.extra = Some(Arc::new(move |text| check.apply_checked(text).map(drop)));
        let extra = json!({"target":"terms.地址","value":{"name":"地址","meaning":"覆盖原定义"}});
        let mut patch = json!({"changes":[extra,
            {"target":"recap","value":"本节核实输入与结果之间的对应关系。"},
            {"target":"notes.42","value":"不应覆盖原注释"},
            {"target":"terms.指针","value":null}]});
        patch["changes"].as_array_mut().unwrap().push(extra);
        assert!(s.submit(&patch.to_string(), false).is_err());
        patch["changes"].as_array_mut().unwrap().pop();
        let accepted = s.submit(&patch.to_string(), false).unwrap();
        assert_eq!(object(&accepted).unwrap()["changes"].as_array().unwrap().len(), 2);
        let result = object(&repair.apply(&accepted).unwrap()).unwrap();
        assert_eq!(result["terms"]["地址"], draft["terms"]["地址"]);
        assert_eq!(result["notes"], draft["notes"]);
        assert!(result["terms"].get("指针").is_none());
    }

    #[test]
    fn article_transport_failure_preserves_targets_and_recovers_only_once() {
        use crate::code2book::article_repair::{Repair, tests::fixture};
        let vars = fixture();
        let original = object(&vars["article_draft"]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let create = || {
            let repair = Repair::prepare(&vars, r#"TARGETS: ["example_result","explanation","recap"]"#)
                .unwrap().unwrap();
            let mut s = session("output_key='article_draft'");
            s.cwd = tmp.path().into();
            s.article_binding = Some(repair.binding());
            s.extra = Some(Arc::new(move |text| repair.apply_checked(text).map(drop)));
            s
        };
        let mut s = create();
        s.bind("old", "writer", "prompt", Default::default());
        let first = json!({"changes":[
            {"target":"example_result","value":original["example_result"]},
            {"target":"explanation","value":original["explanation"]},
            {"target":"recap","value":"先判断输入，再处理返回结果。"}]});
        let err = s.submit(&first.to_string(), false).unwrap_err();
        let before = s.candidate.value.clone();
        let retry = s.retry(&err).unwrap();
        let feedback = object(retry.lines().last().unwrap()).unwrap();
        let example = &feedback["update_example"]["changes"];
        assert_eq!(example.as_array().unwrap().len(), 2);
        assert_eq!(example[0]["target"], "example_result");
        assert_eq!(example[1]["target"], "explanation");
        assert!(!retry.contains("$workflow_update") && !retry.contains("/changes/"));
        // Actual failure shape: replace closed before the second pointer.
        let broken = r#"{"$workflow_update":{"revision":1,"replace":{"/changes/0/value":"甲"},"/changes/1/value":"乙"}}}"#;
        let error = s.submit(broken, false).unwrap_err();
        let retry = s.retry(&error).unwrap();
        assert_eq!(object(retry.lines().last().unwrap()).unwrap()["update_example"], feedback["update_example"]);
        assert!(s.retry(&error).is_none());
        assert_eq!(s.candidate.value, before);
        assert_eq!(s.candidate.revision, 1);
        crate::step_journal::adopt(tmp.path(), "old", "new");
        let mut resumed = create();
        let note = resumed.bind("new", "writer", "prompt", Default::default()).unwrap();
        assert_eq!(object(note.lines().last().unwrap()).unwrap()["update_example"], feedback["update_example"]);
        let corrected = json!({"changes":[
            {"target":"explanation","value":"输入非空时直接返回。"},
            {"target":"example_result","value":"本次调用提前返回。"}]});
        for session in [&mut s, &mut resumed] {
            let accepted = object(&session.submit(&corrected.to_string(), false).unwrap()).unwrap();
            assert_eq!(accepted["changes"][0], corrected["changes"][1]);
            assert_eq!(accepted["changes"][1], corrected["changes"][0]);
            assert_eq!(accepted["changes"][2], first["changes"][2]);
        }
    }

    #[test]
    fn retained_review_sentence_retries_only_the_rejected_change() {
        use crate::code2book::article_repair::{Repair, tests::fixture};
        let mut vars = fixture();
        let mut draft = object(&vars["article_draft"]).unwrap();
        draft["terms"]["指针"] = json!("指针地址永远不会失效。");
        vars.insert("article_draft".into(), draft.to_string());
        let feedback = r#"VERDICT: REJECT
TARGETS: ["recap","terms.指针","answer","example_reason"]
recap：总结不清
terms.指针：[FACT]「指针地址永远不会失效。」「证据@@test=code:L43」影响：忽略释放。建议：核对生命周期。
answer：答案不清
example_reason：未说明原因"#;
        let repair = Arc::new(Repair::prepare(&vars, feedback).unwrap().unwrap());
        for native in [true, false] {
            let encode = |v: &Value| {
                if native { json!({"output":v.to_string()}).to_string() } else { v.to_string() }
            };
            let mut s = session("output_key='article_draft'");
            s.article_binding = Some(repair.binding());
            let check = repair.clone();
            s.extra = Some(Arc::new(move |text| check.apply_checked(text).map(drop)));
            let first = json!({"changes":[
                {"target":"recap","value":"先判断是否返回，再核对释放条件。"},
                {"target":"terms.指针","value":"指针地址永远不会失效。还要注意释放。"},
                {"target":"answer","value":"条件成立时直接返回。"},
                {"target":"example_reason","value":"条件不成立时执行释放操作。"}
            ]});
            let err = s.submit(&encode(&first), native).unwrap_err();
            assert!(err.contains("仍保留被拒绝的原句"), "{err}");
            let retry = s.retry(&err).unwrap();
            let feedback = object(retry.lines().last().unwrap()).unwrap();
            assert_eq!(s.article_text_path(), Some("/changes/1/value"));
            let edits = feedback["issues"].as_array().unwrap();
            assert_eq!(edits.len(), 1);
            assert_eq!(edits[0]["target"], "terms.指针");
            // Appending a sentence cannot resolve the disputed assertion.
            // Revalidate the merged draft without reopening its siblings.
            let stale = json!({"changes":[{"target":"terms.指针","value":"指针地址永远不会失效。还要注意使用范围。"}]});
            let err = s.submit(&encode(&stale), native).unwrap_err();
            assert!(err.contains("仍保留被拒绝的原句"), "{err}");
            let delta = json!({"changes":[{"target":"terms.指针","value":"释放后不能再通过原指针访问对象。"}]});
            let accepted = s.submit(&encode(&delta), native).unwrap();
            let result = object(&repair.apply(&accepted).unwrap()).unwrap();
            assert_eq!(result["terms"]["指针"], delta["changes"][0]["value"]);
            for index in [0, 2, 3] {
                let row = &first["changes"][index];
                assert_eq!(result[row["target"].as_str().unwrap()], row["value"]);
            }
        }
    }

    #[test]
    fn sentence_retries_only_replace_the_failed_sentence_in_a_multi_field_patch() {
        use crate::code2book::article_repair::{Repair, tests::fixture};
        let mut vars = fixture();
        let mut draft = object(&vars["article_draft"]).unwrap();
        draft["explanation"] = json!("先看条件。这里需要解释返回的原因。");
        vars.insert("article_draft".into(), draft.to_string());
        let feedback = r#"VERDICT: REJECT
TARGETS: ["recap","explanation"]
recap：总结不清
explanation：原文“这里需要解释返回的原因”缺少条件"#;
        let repair = Arc::new(Repair::prepare(&vars, feedback).unwrap().unwrap());
        let mut s = session("output_key='article_draft'");
        s.article_binding = Some(repair.binding());
        let check = repair.clone();
        s.extra = Some(Arc::new(move |text| check.apply_checked(text).map(drop)));
        let first = json!({"changes":[{"target":"recap","value":"先核对输入后再判断返回条件。"},
            {"target":"explanation","value":"条件成立。提前返回。"}]});
        let err = s.submit(&first.to_string(), false).unwrap_err();
        let retry = s.retry(&err).unwrap();
        assert!(retry.contains("explanation") && !retry.contains("$workflow_update"));
        assert_eq!(s.article_text_path(), Some("/changes/1/value"));
        let corrected = json!("条件成立时提前返回。");
        let accepted = s.submit(&corrected.to_string(), false).unwrap();
        let result = object(&repair.apply(&accepted).unwrap()).unwrap();
        assert_eq!(result["explanation"], "先看条件。条件成立时提前返回。");
        assert_eq!(result["recap"], "先核对输入后再判断返回条件。");
    }

    #[test]
    fn article_changes_group_literal_glossary_keys_without_replacing_siblings() {
        let mut s = session("output_key='article_draft'");
        s.candidate.stage(json!({"base":"v1","changes":[
            {"target":"terms","value":{"a/b":"旧","~1":"旧","other":"保留"}}
        ]}), None).unwrap();
        s.candidate.reject(Rejection {
            message: "修订释义".into(),
            issues: ["a~1b", "~01"].into_iter().map(|key| Issue {
                path: format!("/changes/0/value/{key}"),
                code: "article_patch".into(),
                message: "缺少说明".into(),
            }).collect(),
        });
        let (mut correction, issues) = s.candidate.article_changes().unwrap();
        assert_eq!(issues.as_array().unwrap().len(), 2);
        assert_eq!(correction, json!({"changes":[{"target":"terms",
            "value":{"a/b":"修订后的释义","~1":"修订后的释义"}}]}));
        correction["changes"][0]["value"]["other"] = json!("越界");
        let merged = s.candidate.article_retry(&correction).unwrap().unwrap();
        assert_eq!(merged["changes"][0]["value"]["other"], "保留");
    }

    #[test]
    fn glossary_collision_can_be_corrected_without_resending_prose() {
        use crate::code2book::article_repair::{Repair, tests::fixture};
        let mut vars = fixture();
        let mut draft = object(&vars["article_draft"]).unwrap();
        draft["terms"]["地址"] = json!("变量存储的位置");
        vars.insert("article_draft".into(), draft.to_string());
        let repair = Repair::prepare(&vars, r#"TARGETS: ["recap","terms.指针"]"#)
            .unwrap().unwrap();
        assert!(repair.prompt("").contains("occupied_term_names"));
        let mut s = session("output_key='article_draft'");
        s.article_binding = Some(repair.binding());
        let repair = Arc::new(repair);
        let check = repair.clone();
        s.extra = Some(Arc::new(move |text| check.apply_checked(text).map(drop)));
        let first = json!({"changes":[
            {"target":"recap","value":"本节核实输入与结果之间的对应关系。"},
            {"target":"terms.指针","value":{"name":"地址","meaning":"覆盖原定义"}}]});
        let err = s.submit(&first.to_string(), false).unwrap_err();
        let retry = s.retry(&err).unwrap();
        assert!(retry.contains("terms.指针") && !retry.contains("$workflow_update"));
        let correction = json!({"changes":[{"target":"terms.指针","value":null}]});
        let accepted = s.submit(&correction.to_string(), false).unwrap();
        let result = object(&repair.apply(&accepted).unwrap()).unwrap();
        assert_eq!(result["recap"], first["changes"][0]["value"]);
        assert_eq!(result["terms"]["地址"], draft["terms"]["地址"]);
        assert!(result["terms"].get("指针").is_none());
    }

    #[test]
    fn complementary_repairs_preserve_fields_and_recheck_unchanged_values() {
        use crate::code2book::article_repair::{Repair, tests::fixture};
        let vars = fixture();
        let repair = Repair::prepare(&vars, r#"TARGETS: ["notes.42","terms.指针","recap"]"#)
            .unwrap().unwrap();
        let original: Value = serde_json::from_str(&vars["article_draft"]).unwrap();
        let base = repair.binding().base;
        assert!(!repair.prompt("").contains(&base));
        let mut s = session("output_key='article_draft'");
        s.article_binding = Some(repair.binding());
        s.extra = Some(Arc::new(move |text| repair.apply_checked(text).map(drop)));
        let first = json!({"changes":[
            {"target":"notes.42","value":"输入非空时会直接返回调用者"},
            {"target":"terms.指针","value":original["terms"]["指针"]}]});
        let err = s.submit(&first.to_string(), false).unwrap_err();
        assert!(s.retry(&err).is_some());
        let mut next = json!({"base":"stale","changes":[
            {"target":"recap","value":"本节核实输入与结果之间的对应关系。"}]});
        assert!(s.submit(&next.to_string(), false).is_err());
        next.as_object_mut().unwrap().remove("base");
        let err = s.submit(&next.to_string(), false).unwrap_err();
        assert!(err.contains("没有变化"), "{err}");
        let retry = s.retry(&err).unwrap();
        assert!(retry.contains("terms.指针") && !retry.contains("$workflow_update"));
        assert!(s.retry(&err).is_none());
        let final_edit = json!({"changes":[
            {"target":"terms.指针","value":"保存变量所在的地址"}]});
        let accepted = s.submit(&final_edit.to_string(), false).unwrap();
        assert_eq!(object(&accepted).unwrap()["base"], base);
        assert_eq!(object(&accepted).unwrap()["changes"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn repair_retry_matches_targets_not_positions_and_rejects_stale_base() {
        let mut s = session("output_key='article_draft'");
        s.extra = Some(Arc::new(|text| {
            let v: Value = serde_json::from_str(text).unwrap();
            if v["base"] == "v1"
                && v["changes"][0]["value"] == "保留"
                && v["changes"][1]["value"] == "修正"
            {
                return Ok(());
            }
            Err(Rejection {
                message: "错误".into(),
                issues: vec![Issue {
                    path: "/changes/1/value".into(),
                    code: "article_patch".into(),
                    message: "修改答案".into(),
                }],
            })
        }));
        assert!(s.submit(r#"{"base":"v1","changes":[{"target":"terms.x","value":"保留"},{"target":"answer","value":"旧"}]}"#,false).is_err());
        for bad in [
            r#"{"target":"terms.x","value":"越界"}"#,
            r#"{"target":"other","value":"越界"}"#,
            r#"{"target":"answer","value":"修正","base":"v0"}"#,
            r#"{"target":"answer","value":"修正","extra":true}"#,
            r#"{"status":"ok","revision":2,"changes":[{"target":"answer","value":"修正"}]}"#,
            r#"{"status":"pass","revision":1,"changes":[{"target":"answer","value":"修正"}]}"#,
            r#"{"status":"ok","changes":[{"target":"answer","value":"修正"}]}"#,
            r#"{"base":"v0","changes":[{"target":"answer","value":"修正"}]}"#,
            r#"{"changes":[{"target":"unknown","value":"修正"}]}"#,
            r#"{"changes":[{"target":"answer","value":"修正"},{"target":"answer","value":"重复"}]}"#,
        ] {
            assert!(s.submit(bad, false).is_err());
        }
        let row = json!({"target":"answer","value":"修正"});
        let single = s.candidate.article_retry(&row).unwrap().unwrap();
        assert_eq!(single["changes"][0]["value"], "保留");
        assert_eq!(single["changes"][1], row);
        assert_eq!(single["base"], "v1");
        let versioned = serde_json::json!({"revision":1,"status":"ok","changes":[{"target":"answer","value":"修正"}]});
        let merged = s.candidate.article_retry(&versioned).unwrap().unwrap();
        assert_eq!(merged["changes"][1]["value"], "修正");
        assert_eq!(merged["base"], "v1");
        assert!(merged.get("status").is_none() && merged.get("revision").is_none());
        let text = s
            .submit(r#"{"changes":[{"target":"answer","value":"修正"}]}"#, false)
            .unwrap();
        assert_eq!(object(&text).unwrap()["changes"][1]["target"], "answer");
    }

    #[test]
    fn typed_diagnostics_preserve_difficult_keys_and_reject_unrelated_changes_atomically() {
        let mut output = session("");
        output.validator = Some(schema(&json!({"type":"object","properties":{
            "z field/with~colon:":{"type":"integer"},"items":{"type":"array","items":{"type":"boolean"}}
        }})).unwrap());
        let mut original = json!({"a":"keep","items":[true,0],"z field/with~colon:":"bad"});
        for index in 0..40 {
            original[format!("padding{index}")] = json!(index);
        }
        let error = output.submit(&original.to_string(), true).unwrap_err();
        let note = output.retry(&error).unwrap();
        let feedback: Value = serde_json::from_str(note.lines().last().unwrap()).unwrap();
        assert_eq!(feedback["allowed_replace_paths"], json!(["/items/1","/z field~1with~0colon:"]));
        assert_eq!(feedback["issues"][0]["code"], "type");
        let mut update = feedback["update_example"].clone();
        update["$workflow_update"]["replace"] = json!({"/items/1":false,"/z field~1with~0colon:":3,"/a":"changed"});
        assert!(output.submit(&update.to_string(), false).unwrap_err().contains("超出"));
        assert_eq!(output.candidate.value.as_ref(), Some(&original));
        update["$workflow_update"]["replace"].as_object_mut().unwrap().remove("/a");
        let result = output.submit(&update.to_string(), false).unwrap();
        assert_eq!(object(&result).unwrap()["a"], "keep");
        assert_eq!(output.candidate.revision, 2);
    }

    #[test]
    fn required_fields_use_a_real_parent_or_full_resubmission() {
        let mut output = session("");
        output.validator = Some(schema(&json!({"type":"object","required":["obj"],
            "properties":{"obj":{"type":"object","required":["missing"],
                "properties":{"child":{"type":"boolean"}}}}})).unwrap());
        let error = output.submit(r#"{"obj":{"child":0}}"#, false).unwrap_err();
        let note = output.retry(&error).unwrap();
        let feedback: Value = serde_json::from_str(note.lines().last().unwrap()).unwrap();
        assert_eq!(feedback["allowed_replace_paths"], json!(["/obj"]));
        assert_eq!(feedback["issues"].as_array().unwrap().len(), 2);
        output.submit("{}", false).unwrap_err();
        let mut feedback = json!({});
        output.describe_correction(&mut feedback, "/obj stale path");
        assert_eq!(feedback["allowed_replace_paths"], json!([]));
        assert!(feedback.get("update_example").is_none());
        assert_eq!(feedback["issues"][0]["code"], "required");
        assert!(output.submit(r#"{"obj":{"missing":true}}"#, false).is_ok());
    }

    #[test]
    fn correction_examples_point_only_to_the_reported_candidate_field() {
        for (error, target) in [
            ("example_reason 连续重复", Some("/example_reason")),
            ("terms.a.b/~ 重复", Some("/terms/a.b~1~0")),
            ("/notes/0/text 重复", Some("/notes/0/text")),
            ("候选中不存在 /notes/0/new", Some("/notes/0")),
            ("unknown 缺少字段", None),
        ] {
            let mut output = session("");
            output.candidate.stage(json!({
                "example_input":"原输入", "example_reason":"原解释",
                "terms":{"a.b/~":"定义"}, "notes":[{"text":"讲解"}]
            }), None).unwrap();
            let note = output.retry(error).unwrap();
            let feedback: Value = serde_json::from_str(note.lines().last().unwrap()).unwrap();
            let update = &feedback["update_example"]["$workflow_update"];
            if let Some(path) = target {
                assert_eq!(update["replace"], json!({(path):"按原字段类型填写完整新值"}));
                let revised = output.candidate.replace(update).unwrap();
                assert_eq!(revised["example_input"], "原输入");
            } else {
                assert!(feedback.get("update_example").is_none());
            }
        }
    }

    #[test]
    fn missing_field_feedback_lists_real_parent_pointers_without_inventing_children() {
        let mut output = session("");
        let original = json!({"articles":[{"coverage":{"stages":["branch"]}}],"a/b~":0});
        output.candidate.stage(original.clone(), None).unwrap();
        let error = output.candidate.replace(&json!({"revision":1,"replace":{
            "/articles/0/coverage/condition":"new"
        }})).unwrap_err();
        let note = output.retry(&error).unwrap();
        let feedback: Value = serde_json::from_str(note.lines().last().unwrap()).unwrap();
        let paths = feedback["existing_paths_sample"].as_array().unwrap();
        assert!(paths.iter().all(|p| original.pointer(p.as_str().unwrap()).is_some()));
        assert!(paths.contains(&json!("/articles/0/coverage")));
        assert!(paths.contains(&json!("/a~1b~0")));
        assert_eq!(output.candidate.value.as_ref(), Some(&original));
        let edited = output.candidate.replace(&json!({"revision":1,"replace":{
            "/articles/0/coverage":{"stages":["branch"],"condition":"new"}
        }})).unwrap();
        assert_eq!(edited["articles"][0]["coverage"]["condition"], "new");
    }

    #[test]
    fn correction_is_atomic_and_bound_to_one_candidate() {
        let mut output = session(
            "[output_contract.schema]\ntype='object'\nrequired=['a']\nproperties.a.type='integer'",
        );
        let error = output
            .submit(r#"{"a":"bad","b":"keep"}"#, true)
            .unwrap_err();
        assert!(output.retry(&error).unwrap().contains("/a"));
        assert!(output.retry(&error).is_none());
        for command in [
            r#"{"$workflow_update":{"revision":0,"replace":{"/a":1}}}"#,
            r#"{"$workflow_update":{"revision":1,"replace":{"/a":1,"/z":1}}}"#,
        ] {
            assert!(output.submit(command, false).is_err());
            assert_eq!(output.candidate.value.as_ref().unwrap()["a"], "bad");
        }
        let result = output
            .submit(
                r#"{"$workflow_update":{"revision":1,"replace":{"/a":1}}}"#,
                false,
            )
            .unwrap();
        assert_eq!(object(&result).unwrap(), json!({"a":1,"b":"keep"}));
    }

    #[test]
    fn verdict_update_keeps_prose_and_terminal_marker() {
        let mut output = session("require_verdict_json=true");
        let body = "核查结果\n```json\n{\"issues\":42}\n```\nVERDICT: PASS";
        assert!(output.submit(body, false).is_err());
        let next = output
            .submit(
                r#"{"$workflow_update":{"revision":1,"replace":{"/issues":[]}}}"#,
                false,
            )
            .unwrap();
        assert_eq!(next, body.replace("42", "[]"));
    }

    #[test]
    fn invalid_contracts_and_unknown_envelope_fields_fail_closed() {
        assert!(schema(&json!({"type":"object","properties":{"a":{"type":"typo"}}})).is_err());
        let mut output = session("");
        assert!(output
            .submit(r#"{"output":"ok","approved":true}"#, true)
            .is_err());
        assert_eq!(output.submit(r#"{"output":"ok"}"#, true).unwrap(), "ok");
    }

    #[test]
    fn catalog_has_valid_result_channels() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../config/workflows");
        let (mut files, mut roles, mut steps) = (0, 0, 0);
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                continue;
            }
            let def: WorkflowDef =
                toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            def.validate().unwrap_or_else(|e| panic!("{path:?}: {e}"));
            files += 1;
            for step in def.steps {
                steps += 1;
                for _speaker in step.declared_roles() {
                    let channel = Session::new(
                        Arc::new(step.clone()),
                        PathBuf::new(),
                        None,
                        Default::default(),
                        0,
                    )
                    .unwrap();
                    schema(&channel.tool(false).parameters).unwrap();
                    roles += 1;
                }
            }
        }
        eprintln!("checked {files} workflows, {steps} steps, {roles} speaker bindings");
        assert!(files >= 34 && roles > 0);
    }

    #[test]
    fn native_channels_preserve_control_markers_and_validate_contents() {
        let mut verdict = session("require_verdict_json=true");
        assert!(verdict
            .submit(
                r#"{"issues":[{"severity":"blocking","id":"a","summary":"bad"}]}"#,
                true
            )
            .is_err());
        let reply = verdict
            .submit(
                r#"{"issues":[],"before":"summary","after":"VERDICT: PASS"}"#,
                true,
            )
            .unwrap();
        assert!(reply.starts_with("summary\n") && reply.ends_with("VERDICT: PASS"));
        assert!(parse_verdict_issues(&reply).unwrap().is_empty());
        let mut patch = session("patch_from='draft'");
        patch.extra = upstream_check(
            &patch.step,
            &HashMap::from([("draft".into(), "draft text".into())]),
            Path::new("."),
        );
        assert!(patch
            .submit(r#"{"ops":[{"field":"bad","task":"x","set":1}]}"#, true)
            .is_err());
        assert!(patch
            .submit(
                r#"{"$workflow_update":{"revision":1,"replace":{"/ops":[]}}}"#,
                false
            )
            .is_ok());
        let mut plan = session("require_plan_tasks=true\nrequire_needs_split=true");
        assert!(plan.submit(r#"{"tasks":[{"title":"t"}]}"#, true).is_err());
        let tasks = json!({"tasks":[{"title":"t","needs_split":false}]});
        assert!(schema(&plan.tool(false).parameters)
            .unwrap()
            .is_valid(&tasks));
        assert!(plan
            .submit(&tasks.to_string(), true)
            .unwrap()
            .contains("needs_split"));
        assert_eq!(session("").tool(true).strict, Some(true));
        assert_eq!(session("").tool(false).strict, None);
        assert!(plan.tool(true).strict.is_none());
    }

    #[test]
    fn experiment_normalization_and_scoped_retry_preserve_accepted_fields() {
        let mut s = session("");
        s.experiment_batch = Some(Arc::new(crate::code2book::records::normalize_batch));
        s.extra = Some(Arc::new(|text| {
            let v: Value = serde_json::from_str(text).unwrap();
            assert_eq!(v["articles"][0]["coverage"]["contrast"]["case_id"], "cold");
            assert_eq!(v["articles"][0]["coverage"]["case_id"], "warm");
            if v["articles"][1]["coverage"]["observe"] == "bad" {
                return Err(Rejection {
                    message: "缺中文".into(),
                    issues: vec![Issue {
                        code: "experiment".into(),
                        message: "缺中文".into(),
                        path: "/articles/1/coverage/observe".into(),
                    }],
                });
            }
            Ok(())
        }));
        let batch = json!({"articles":[
            {"key":"a","coverage":{"observe":"保留"},"contrast":{"observe":"冷启动"},"case_id":"warm","contrast_case_id":"cold"},
            {"key":"b","coverage":{"observe":"bad"}}
        ]});
        let err = s.submit(&batch.to_string(), false).unwrap_err();
        assert!(s.strict());
        assert!(s
            .retry(&err)
            .unwrap()
            .contains("/articles/1/coverage/observe"));
        assert!(s
            .submit(&batch.to_string().replace(r#""b""#, r#""c""#), false)
            .is_err());
        let fixed = s
            .submit(
                &batch
                    .to_string()
                    .replace("保留", "篡改")
                    .replace("bad", "修正"),
                false,
            )
            .unwrap();
        assert!(fixed.contains("保留") && fixed.contains("修正") && !fixed.contains("篡改"));
    }

    #[test]
    fn malformed_delta_retains_keyed_diagnostics_and_only_gets_one_format_retry() {
        let mut s = session("");
        s.correction_keys = Some(vec!["first".into(), "second".into()]);
        s.extra = Some(Arc::new(|text| {
            let v: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
            if v["articles"][0]["coverage"]["observe"] == "fixed" {
                return Ok(());
            }
            Err(format!("{}articles.second.coverage.observe", super::super::review::UNCHANGED_FIELDS).into())
        }));
        let original = json!({"articles":[
            {"key":"second","coverage":{"observe":"old","condition":"keep"}},
            {"key":"first","title":"keep"}
        ]});
        let err = s.submit(&original.to_string(), false).unwrap_err();
        let feedback = s.retry(&err).unwrap();
        assert!(feedback.contains("/articles/0/coverage/observe"));
        assert!(!feedback.contains("/articles/1/coverage"));
        let err = s.submit(r#"{"articles":[{"key":"second","coverage":{"observe":"oops"bad"#, false).unwrap_err();
        let feedback = s.retry(&err).unwrap();
        assert!(feedback.contains("pending_correction") && feedback.contains("articles.second.coverage.observe"));
        assert!(s.retry(&err).is_none());
        assert_eq!(s.candidate.value.as_ref(), Some(&original));
        let patch = json!({"$workflow_update":{"revision":1,"replace":{"/articles/0/coverage/observe":"fixed"}}});
        let result: Value = serde_json::from_str(&s.submit(&patch.to_string(), false).unwrap()).unwrap();
        assert_eq!(result["articles"][0]["coverage"]["condition"], "keep");
        assert_eq!(result["articles"][1], original["articles"][1]);
    }

    #[test]
    fn scoped_correction_does_not_extend_semantic_retries_or_guess_missing_paths() {
        let mut s = session("");
        s.correction_keys = Some(vec!["entry".into()]);
        s.extra = Some(Arc::new(|_| Err(format!("{}articles.entry.coverage.observe",
            super::super::review::UNCHANGED_FIELDS).into())));
        for n in 0..2 {
            let err = s.submit(r#"{"articles":[{"key":"entry","title":"keep"}]}"#, false).unwrap_err();
            let feedback = s.retry(&err);
            assert_eq!(feedback.is_some(), n == 0);
            assert!(!feedback.unwrap_or_default().contains("allowed_replace_paths"));
        }
    }

    #[test]
    fn scoped_article_lines_are_atomic_and_bounded_by_review_keys() {
        let mut output = session("");
        let keys = vec!["a".into(), "b".into()];
        output.correction_keys = Some(keys.clone());
        let a = r#"{"articles":[{"key":"a","question":"问题"}]}"#;
        let b = r#"{"articles":[{"key":"b","title":"标题"}]}"#;
        let text = format!("{a}\n{b}");
        let result = output.submit(&text, false).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap()["articles"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        for bad in [
            a,
            "bad",
            r#"{"articles":[{"key":"c"}]}"#,
            r#"{"articles":[{"key":"b"}],"layout":[]}"#,
        ] {
            assert!(article_lines(&format!("{a}\n{bad}"), &keys).is_none());
        }
    }

    #[test]
    fn source_replacement_does_not_replay_rejected_appends() {
        let mut output = session("");
        let keys = vec!["entry".to_string()];
        output.candidate.value = Some(json!({"articles":[{"key":"entry","question":"问题","add_sources":[1]}]}));
        let replace = json!({"articles":[{"key":"entry","supporting_sources":[2]}]});
        let merged = output.candidate.merge_article_correction(&keys,&replace).unwrap();
        assert_eq!(merged,json!({"articles":[{"key":"entry","question":"问题","supporting_sources":[2]}]}));
        let both = json!({"articles":[{"key":"entry","supporting_sources":[2],"add_sources":[3]}]});
        let merged = output.candidate.merge_article_correction(&keys,&both).unwrap();
        assert_eq!(merged["articles"][0]["add_sources"],json!([3]));
    }

    #[test]
    fn complementary_prose_retries_must_complete_the_exact_template() {
        let expected = json!({"question":"why","condition":"start","observe":"end"});
        for (prior, retry) in [
            (json!({"question":"why"}), json!({"condition":"start","observe":"end"})),
            (json!({"articles":[{"key":"entry","coverage":{"condition":"start","observe":"end"}}]}),
             json!({"question":"why"})),
        ] {
            let mut output = session("");
            output.correction_keys = Some(vec!["entry".into()]);
            let required = expected.clone();
            output.extra = Some(Arc::new(move |text| {
                if serde_json::from_str::<Value>(text).unwrap() == required {
                    Ok(())
                } else {
                    Err("incomplete or unauthorized".to_owned().into())
                }
            }));
            assert!(output.submit(&prior.to_string(), false).is_err());
            let response = output.submit(&retry.to_string(), false).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&response).unwrap(), expected);
            for invalid in [json!({"title":"extra"}), json!({"key":"other","question":"why"}),
                json!({"condition":"start","coverage":{"condition":"start"}})]
            {
                assert!(merge_prose_delta(&["entry".into()], &prior, &invalid, output.extra.as_ref()).is_none());
            }
        }
    }

    #[test]
    fn prose_pointer_retry_preserves_siblings_and_revalidates_the_candidate() {
        let keys = vec!["entry".to_string()];
        let original = json!({"question":"为什么","condition":"初稿","observe":"结果"});
        let mut output = session("");
        output.correction_keys = Some(keys.clone());
        output.extra = Some(Arc::new(|text| {
            let v: Value = object(text).unwrap();
            if v != json!({"question":"为什么","condition":"修正","observe":"结果"}) {
                return Err("condition 需要修正".to_string().into());
            }
            Ok(())
        }));
        assert!(output.submit(&original.to_string(), false).is_err());
        assert!(output.submit(r#"{"/condition":"仍有误"}"#, false).is_err());
        assert_eq!(output.candidate.value.as_ref().unwrap()["question"], "为什么");
        let text = output.submit("```json\n{\"/condition\":\"修正\"}\n```", false).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["observe"],"结果");
        for bad in [json!({"/key":"other"}),json!({"/title":"extra"}),json!({"/condition":null}),
            json!({"/coverage/condition":"extra"}),json!({"/condition":"x","question":"y"})] {
            assert!(merge_prose_delta(&keys,&original,&bad,None).is_none());
        }
    }

    #[test]
    fn short_title_correction_preserves_the_other_prose_slots() {
        let keys = vec!["entry".to_string()];
        let original = json!({"title":"too long","question":"why","condition":"start","observe":"end"});
        for delta in [json!({"title":"ok"}), json!({"articles":[{"key":"entry","title":"ok"}]})] {
            let mut output = session("");
            output.correction_keys = Some(keys.clone());
            output.extra = Some(Arc::new(|text| {
                let v: Value = serde_json::from_str(text).unwrap();
                if v != json!({"title":"ok","question":"why","condition":"start","observe":"end"}) {
                    return Err("invalid template".to_string().into());
                }
                Ok(())
            }));
            assert!(output.submit(&original.to_string(), false).is_err());
            assert!(output.submit(r#"{"title":"still too long"}"#, false).is_err());
            assert_eq!(output.candidate.value.as_ref().unwrap()["question"], "why");
            assert!(output.submit(&delta.to_string(), false).is_ok());
        }
        for bad in [json!({"key":"other","title":"ok"}), json!({"source":"fake"}),
                    json!({"title":null}), json!({"contrast_condition":"unexpected"})] {
            assert!(merge_prose_delta(&keys, &original, &bad, None).is_none());
        }
    }

    #[test]
    fn single_article_retry_merges_missing_fields_but_prefers_valid_replacements() {
        let mut output = session("");
        output.correction_keys = Some(vec!["entry".into()]);
        output.extra = Some(Arc::new(|text| {
            let v: Value = serde_json::from_str(text).unwrap();
            let row = &v["articles"][0];
            if row["key"] != "entry" || row["source"].is_null() || row["question"].is_null() {
                return Err("missing required fields".to_string().into());
            }
            Ok(())
        }));
        let original = json!({"articles":[{"key":"entry","source":{"start":3},"coverage":{"observe":"观察"}}]});
        assert!(output.submit(&original.to_string(), false).is_err());
        let delta = json!({"articles":[{"key":"entry","question":"问题"}]});
        let accepted: Value =
            serde_json::from_str(&output.submit(&delta.to_string(), false).unwrap()).unwrap();
        let mut expected = original.clone();
        expected["articles"][0]["question"] = json!("问题");
        assert_eq!(accepted, expected);
        let full = json!({"articles":[{"key":"entry","question":"更正","source":{"start":4}}]});
        let accepted: Value =
            serde_json::from_str(&output.submit(&full.to_string(), false).unwrap()).unwrap();
        assert_eq!(accepted, full);
    }

    #[test]
    fn article_retries_use_the_same_coverage_paths_as_experiment_batches() {
        let mut output = session("");
        output.correction_keys = Some(vec!["entry".into()]);
        let raw = json!({"articles":[{"key":"entry","question":"Q","observe":"O"}]});
        let accepted: Value = serde_json::from_str(&output.submit(&raw.to_string(), false).unwrap()).unwrap();
        assert_eq!(accepted, json!({"articles":[{"key":"entry","question":"Q","coverage":{"observe":"O"}}]}));
        assert_eq!(output.candidate.value, Some(accepted));
        let mut nested = json!({"articles":[{"key":"entry","coverage":{"observe":"O","add_sources":[1]}}]});
        assert!(crate::code2book::records::nest_coverage(&mut nested));
        assert_eq!(nested,json!({"articles":[{"key":"entry","coverage":{"observe":"O"},"add_sources":[1]}]}));
        let mut conflict = json!({"articles":[{"key":"entry","observe":"A","coverage":{"observe":"B"}}]});
        assert!(!crate::code2book::records::nest_coverage(&mut conflict));
        assert_eq!(conflict["articles"][0]["observe"], "A");
        assert_eq!(conflict["articles"][0]["coverage"]["observe"], "B");
    }

    #[test]
    fn all_keys_can_submit_only_missing_fields_without_erasing_prior_changes() {
        let mut output = session("");
        output.correction_keys = Some(vec!["a".into(), "b".into()]);
        output.extra = Some(Arc::new(|text| {
            let v: Value = serde_json::from_str(text).unwrap();
            for row in v["articles"].as_array().unwrap() {
                if row["question"].is_null() || row["source"].is_null() {
                    return Err("missing required fields".to_string().into());
                }
            }
            Ok(())
        }));
        let original = json!({"articles":[{"key":"a","question":"A"},{"key":"b","source":2}]});
        assert!(output.submit(&original.to_string(), false).is_err());
        let delta = json!({"articles":[{"key":"b","question":"B"},{"key":"a","source":1}]});
        let accepted: Value = serde_json::from_str(&output.submit(&delta.to_string(), false).unwrap()).unwrap();
        assert_eq!(accepted, json!({"articles":[{"key":"b","question":"B","source":2},
                                               {"key":"a","question":"A","source":1}]}));
    }

    #[test]
    fn scoped_review_correction_rechecks_all_articles_and_preserves_sibling_fields() {
        let mut output = session("");
        output.correction_keys = Some((0..8).map(|i| format!("p{i}")).collect());
        output.extra = Some(Arc::new(|text| {
            let v: Value = serde_json::from_str(text).unwrap();
            let rows = v["articles"].as_array().unwrap();
            if rows.len() != 8 || rows[5]["coverage"]["contrast"]["observe"] != "新观察" {
                return Err("需要八篇完整修订及修正后的观察".to_string().into());
            }
            Ok(())
        }));
        let original = json!({"articles": (0..8).map(|i| json!({
            "key":format!("p{i}"),"question":format!("问题{i}"),
            "coverage":{"observe":"主实验","contrast":{"condition":"保留","observe":"旧观察"}}
        })).collect::<Vec<_>>()});
        assert!(output.submit(&original.to_string(), false).is_err());
        assert!(output.strict());
        let invalid = json!({"articles":[{"key":"p5","question":"补充问题"}]});
        assert!(output.submit(&invalid.to_string(), false).is_err());
        assert_eq!(output.candidate.value.as_ref().unwrap()["articles"].as_array().unwrap().len(), 8);
        let delta = json!({"articles":[{"key":"p5","coverage":{"contrast":{"observe":"新观察"}}}]});
        let accepted: Value = serde_json::from_str(&output.submit(&delta.to_string(), false).unwrap()).unwrap();
        let mut expected = original.clone();
        expected["articles"][5]["question"] = json!("补充问题");
        expected["articles"][5]["coverage"]["contrast"]["observe"] = json!("新观察");
        assert_eq!(accepted, expected);

        let keys = output.correction_keys.as_ref().unwrap();
        for other in [
            json!({"articles":[{"key":"foreign"}]}),
            json!({"articles":[{"key":"p5"},{"key":"p5"}]}),
            json!({"articles":[{"key":"p5"}],"insertions":[{}]}),
            original,
        ] {
            assert!(output.candidate.merge_article_correction(keys, &other).is_none());
        }
    }

    #[test]
    fn experiment_batch_uses_bounded_item_closer_repair() {
        let mut s = session("");
        s.experiment_batch = Some(Arc::new(crate::code2book::records::normalize_batch));
        let raw = r#"{"articles":[{"key":"decay","coverage":{"observe":"保留 } 字符"},"contrast":{"observe":"对照"}}}]}"#;
        let result: Value = serde_json::from_str(&s.submit(raw, false).unwrap()).unwrap();
        assert_eq!(result["articles"][0]["coverage"]["observe"], "保留 } 字符");
        assert_eq!(result["articles"][0]["coverage"]["contrast"]["observe"], "对照");
        assert!(s.submit(raw.trim_end_matches('}'), false).is_err());
    }

    #[test]
    fn experiment_retry_closes_only_the_outer_object_and_checks_revision() {
        let mut s = session("");
        s.experiment_batch = Some(Arc::new(crate::code2book::records::normalize_batch));
        s.extra = Some(Arc::new(|text| {
            if text.contains("补充") {
                return Ok(());
            }
            Err(Rejection {
                message: "缺少观察".into(),
                issues: vec![Issue {
                    path: "/articles/0/coverage/observe".into(),
                    code: "experiment".into(),
                    message: "缺少观察".into(),
                }],
            })
        }));
        s.submit(
            r#"{"articles":[{"key":"a","coverage":{"observe":""}}]}"#,
            false,
        )
        .unwrap_err();
        let patch = r#"{"$workflow_update":{"revision":1,"replace":{"/articles/0/coverage/observe":"补充"}}"#;
        for bad in [
            patch.replace(":1,", ":2,"),
            patch.replace("/observe", "/condition"),
            patch.trim_end_matches('}').to_owned(),
        ] {
            assert!(s.submit(&bad, false).is_err());
        }
        assert!(s.submit(patch, false).unwrap().contains("补充"));
    }

    #[test]
    fn experiment_envelope_alias_never_widens_a_field_repair() {
        let mut s = session("");
        s.experiment_batch = Some(Arc::new(crate::code2book::records::normalize_batch));
        s.extra = Some(Arc::new(|text| {
            if object(text)?["articles"][0]["coverage"]["observe"] == "修正" {
                return Ok(());
            }
            Err(Rejection {
                message: "核实".into(),
                issues: vec![Issue {
                    path: "/articles/0/coverage/observe".into(),
                    code: "experiment".into(),
                    message: "修订观察".into(),
                }],
            })
        }));
        s.submit(
            r#"{"articles":[{"key":"a","coverage":{"observe":"","condition":"保留"}}]}"#,
            false,
        )
        .unwrap_err();
        let delta = r#"{"workflow_update":{"revision":1,"replace":{"/articles":[{"key":"a","coverage":{"observe":"修正","condition":"忽略"}}]}}"#;
        for bad in [
            delta.replace(":1,", ":2,"),
            delta.replace(r#""a""#, r#""b""#),
        ] {
            assert!(s.submit(&bad, false).is_err());
        }
        let fixed = s.submit(delta, false).unwrap();
        assert_eq!(
            object(&fixed).unwrap()["articles"][0]["coverage"]["condition"],
            "保留"
        );
    }

    #[test]
    fn experiment_update_repairs_only_a_unique_authorized_pointer_quote() {
        let mut s = session("");
        s.experiment_batch = Some(Arc::new(crate::code2book::records::normalize_batch));
        s.extra = Some(Arc::new(|text| {
            let v: Value = serde_json::from_str(text).unwrap();
            let other = &v["articles"][0]["coverage"]["contrast"];
            if other["condition"] == "" || other["observe"] == "" {
                return Err(Rejection {
                    message: "补对照".into(),
                    issues: ["condition", "observe"]
                        .iter()
                        .map(|name| Issue {
                            path: format!("/articles/0/coverage/contrast/{name}"),
                            code: "experiment".into(),
                            message: "缺字段".into(),
                        })
                        .collect(),
                });
            }
            Ok(())
        }));
        let original = r#"{"articles":[{"key":"a","coverage":{"stages":["branch"],"contrast":{"condition":"","observe":""}}}]}"#;
        s.submit(original, false).unwrap_err();
        let patch = r#"{"$workflow_update":{"revision":1,"replace":{"/articles/0/coverage/contrast/condition":"条件",""/articles/0/coverage/contrast/observe":"结果"}}}"#;
        for bad in [
            patch.replace("contrast/observe", "stages"),
            patch.replace("revision\":1", "revision\":2"),
            patch.replace("结果", "结果\""),
            patch.replace(
                "条件",
                "条件\",\"/articles/0/coverage/contrast/observe\":\"重复",
            ),
        ] {
            assert!(s.submit(&bad, false).is_err(), "{bad}");
        }
        let result = s.submit(patch, false).unwrap();
        assert!(result.contains("结果") && result.contains("branch"));
    }

    #[test]
    fn graph_records_are_json_values_even_when_pretty_printed() {
        let rows = r#"{"record":"part","title":"标题"}
{"record":"item","title":"问题",
 "text":"如何验证？"}"#;
        let batch = record_batch(rows).unwrap();
        assert_eq!(batch["records"].as_array().unwrap().len(),2);
        assert_eq!(batch["records"][1]["text"],"如何验证？");
        let bad = record_batch(&format!("{rows} trailing")).unwrap();
        assert!(bad["records"].as_array().unwrap().iter().any(Value::is_string));
        assert!(record_batch(&rows.repeat(38)).is_none());
    }

    #[test]
    fn record_stream_accepts_only_complete_trailing_transport_closers() {
        let rows = r#"{"record":"part","title":"A","text":"B"}
{"record":"lesson-4","title":"C","text":"D"}"#;
        let frame = "</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";
        let clean = record_batch(rows).unwrap();
        assert_eq!(record_batch(&format!("{rows}{frame}")).unwrap(), clean);
        for bad in [
            format!("{rows}{frame}extra"),
            format!("{rows}{frame}{frame}"),
            format!("{rows}</｜｜DSML｜｜ parameter>"),
            format!("{rows}{{{frame}"),
            format!("{rows}{frame}\n{rows}"),
        ] {
            let staged = record_batch(&bad).unwrap();
            assert!(staged["records"].as_array().unwrap().iter().any(Value::is_string));
        }
    }

    #[test]
    fn graph_retry_can_fill_missing_ids_but_cannot_overwrite_siblings() {
        let mut s = session("");
        s.require_records = true;
        s.record_decoder = Some(Arc::new(|rows| {
            let ids = rows
                .iter()
                .map(|r| r["record"].as_str())
                .collect::<Vec<_>>();
            if ids == [Some("part"), Some("ch-2")] {
                Ok(json!({"assembled":rows}))
            } else {
                Err("missing or duplicate record".to_owned().into())
            }
        }));
        let part = r#"{"record":"part","title":"保留原题"}"#;
        let chapter = r#"{"record":"ch-2","title":"补充章节"}"#;
        assert!(s.submit(part, false).is_err());
        let base = s.candidate.value.as_ref().unwrap();
        let decode = s.record_decoder.as_ref().unwrap();
        assert!(complete_records(base, &record_batch(part).unwrap(), decode).is_none());
        assert!(
            complete_records(
                base,
                &json!({"records":[{"record":"ch-2"}],"extra":1}),
                decode
            )
            .is_none()
        );
        let broken = format!(r#"{part}
{{"record":"ch-2","title":"正文 "引号"}}"#);
        let staged = record_batch(&broken).unwrap();
        assert!(complete_records(&staged, &record_batch(part).unwrap(), decode).is_none());
        let mut retry = session("");
        retry.require_records = true;
        retry.record_decoder = Some(decode.clone());
        assert!(retry.submit(&broken, false).is_err());
        let repaired = retry.submit(chapter, false).unwrap();
        assert!(repaired.contains("保留原题") && repaired.contains("补充章节"));
        let merged = s.submit(chapter, false).unwrap();
        assert!(merged.contains("保留原题") && merged.contains("补充章节"));
    }

    #[test]
    fn graph_retry_repairs_only_invalid_objects_and_preserves_blueprint_order() {
        let mut s = session("");
        s.require_records = true;
        s.record_decoder = Some(Arc::new(|rows| {
            if rows.len() == 4 && rows.iter().all(crate::code2book::records::valid_graph_copy) {
                Ok(json!({"assembled":rows}))
            } else {
                Err("invalid graph copy".to_owned().into())
            }
        }));
        let original = r#"{"record":"part","title":"保留原题","text":"目标"}
{"record":"ch-1","terms":["a"],"text":"第一章"}
{"record":"lesson-1","title":"文章","text":"问题"}
{"record":"ch-2","terms":["b"],"text":"第二章"}"#;
        assert!(s.submit(original, false).is_err());
        let fix = r#"{"record":"ch-2","title":"乙","text":"第二章"}
{"record":"ch-1","title":"甲","text":"第一章"}"#;
        let base = s.candidate.value.as_ref().unwrap();
        let decode = s.record_decoder.as_ref().unwrap();
        for extra in ["part", "ch-1"] {
            let mixed = format!(r#"{fix}
{{"record":"{extra}","title":"覆盖","text":"重复"}}"#);
            assert!(complete_records(base, &record_batch(&mixed).unwrap(), decode).is_none());
        }
        let result: Value = serde_json::from_str(&s.submit(fix, false).unwrap()).unwrap();
        let rows = &result["assembled"];
        assert_eq!(rows[0]["title"], "保留原题");
        assert_eq!(rows[1]["title"], "甲");
        assert_eq!(rows[2]["title"], "文章");
        assert_eq!(rows[3]["title"], "乙");
    }

    #[test]
    fn required_records_cannot_be_bypassed_by_a_legacy_outline() {
        let mut s = session("");
        s.require_records = true;
        s.record_decoder = Some(Arc::new(|_| Ok(json!({"assembled": true}))));
        assert!(s.strict());
        assert!(s.submit(r#"{"parts":[]}"#, false).is_err());
        assert!(
            s.submit(r#"{"record":"book"}"#, false)
                .unwrap()
                .contains("assembled")
        );
    }

    #[test]
    fn full_outline_echo_only_changes_authorized_stages() {
        let mut s = session("");
        s.record_decoder = crate::code2book::records::decoder(
            r#"{"revision":"abc","format":"md","topic":"test","files":{}}"#,
        );
        let batch = r#"{"record":"plan","title":"书名","promise":"追踪请求"}
{"record":"part","title":"起步","goal":"运行"}
{"record":"chapter","key":"one","title":"入口","goal":"观察调用"}
{"record":"article","key":"start","title":"入口","question":"调用谁","source":{"path":"a.c","symbol":"start","start":1,"end":2},"stages":["state"]}
{"record":"article","key":"end","title":"出口","question":"如何结束","source":{"path":"a.c","symbol":"end","start":3,"end":5},"stages":["branch","result"]}
{"record":"end"}"#;
        let error = s.submit(batch, false).unwrap_err();
        let feedback = s.retry(&error).unwrap();
        assert!(feedback.contains("/records/3/stages"));
        let echo = batch
            .replace("[\"state\"]", "[\"state\",\"entry\"]")
            .replace("如何结束", "篡改内容");
        assert!(s
            .submit(&echo.replace("\"key\":\"end\"", "\"key\":\"other\""), false)
            .is_err());
        assert!(s.submit("{}", false).is_err());
        let approved = s.submit(&echo, false).unwrap();
        assert!(approved.contains("如何结束"));
        assert!(!approved.contains("篡改内容"));
    }

    #[test]
    fn outline_plan_reports_all_locations_and_rechecks_the_whole_revision() {
        let survey = r#"{"revision":"abc","format":"md","topic":"test","files":{}}"#;
        let mut s = session("");
        s.record_decoder = crate::code2book::records::decoder(survey);
        s.extra = Some(Arc::new(move |text| {
            crate::code2book::records::Draft::start(Path::new("."), text, survey).map(drop)
        }));
        let batch = r#"{"record":"plan","title":"书名","promise":"跟踪请求"}
{"record":"part","title":"起步","goal":"验证过程"}
{"record":"chapter","key":"first","title":"入口","goal":"了解分配"}
{"record":"article","key":"a","title":"入口","question":"指针<字段>","source":{"path":"a.c","symbol":"a","start":1,"end":25},"supporting_sources":[{"path":"b.c","symbol":"b","start":1,"end":30}],"stages":["entry","branch"]}
{"record":"chapter","key":"second","title":"出口","goal":"了解释放"}
{"record":"article","key":"b","title":"出口","question":"怎样释放","after":["a"],"source":{"path":"c.c","symbol":"c","start":1,"end":38},"stages":["state","result"]}
{"record":"end"}"#;
        let mut broken = session("");
        broken.record_decoder = s.record_decoder.clone();
        broken.extra = s.extra.clone();
        let invalid = batch.replace("\"first\"", "\"bad key\"");
        let error = broken.submit(&invalid, false).unwrap_err();
        assert!(broken.retry(&error).unwrap().contains("/records/2/key"));
        let fix = json!({"$workflow_update":{"revision":1,"replace":{
            "/records/2":{"record":"chapter","key":"fixed","title":"无关更改"}
        }}});
        // Other invalid rows remain blocked.
        assert!(broken.submit(&fix.to_string(), false).unwrap_err().contains("提交 25 行"));
        let chapter = &broken.candidate.value.as_ref().unwrap()["records"][2];
        assert_eq!(chapter["key"], "fixed");
        assert_eq!(chapter["title"], "入口");
        let error = s.submit(batch, false).unwrap_err();
        let note = s.retry(&error).unwrap();
        let feedback: Value = serde_json::from_str(note.lines().last().unwrap()).unwrap();
        assert_eq!(
            feedback["allowed_replace_paths"],
            json!([
                "/records/3/question",
                "/records/3/source",
                "/records/3/supporting_sources/0",
                "/records/5/source"
            ])
        );
        assert!(s.strict());
        let patch = |changes: Value| {
            json!({"$workflow_update":{
                "revision":1,"replace":changes
            }})
            .to_string()
        };
        let unrelated = patch(json!({"/records/3/question":"如何访问", "/records/5/title":"改名"}));
        assert!(s.submit(&unrelated, false).unwrap_err().contains("范围"));
        let echo = patch(json!({"/records/5/title":"出口"}));
        assert!(s.submit(&echo, false).unwrap_err().contains("范围"));
        let partial = patch(json!({"/records/3/question":"如何访问", "/records/5/title":"出口"}));
        let alias = |raw: &str| raw.replace("$workflow_update", "workflow_update");
        assert!(s.submit(&alias(&unrelated), false).unwrap_err().contains("范围"));
        assert!(s.submit(&alias(&partial).replace("\"revision\":1", "\"revision\":0"), false)
            .unwrap_err().contains("版本"));
        let remaining = s.submit(&alias(&partial), false).unwrap_err();
        assert_eq!(remaining.lines().count(), 3);
        assert!(remaining.contains("提交 38 行"));
        assert!(!remaining.contains("question"));
        assert!(s.retry(&remaining).is_none());
        assert!(s.strict());
    }

    #[test]
    fn article_record_repair_survives_resume_without_replacing_other_chapters() {
        let tmp = tempfile::tempdir().unwrap();
        let create = || {
            let mut s = session("");
            s.cwd = tmp.path().into();
            s.record_decoder = crate::code2book::records::decoder(
                r#"{"revision":"abc","format":"md","topic":"test","files":{}}"#,
            );
            s
        };
        let batch = r#"{"record":"book","title":"书","promise":"验证操作"}
{"record":"part","title":"开始","goal":"运行"}
{"record":"chapter","key":"first","title":"第一章","goal":"进入"}
{"record":"article","key":"start","title":"入口","question":"调用谁","source":{"path":"a.c","symbol":"start","start":1,"end":2}}
{"record":"chapter","key":"second","title":"第二章","goal":"返回"}
{"record":"article","key":"broken"
{"record":"end"}"#;
        let mut invalid = create();
        let bad = batch.replacen("article", "wrong", 1);
        let errors = invalid.submit(&bad, false).unwrap_err();
        let retry = invalid.retry(&errors).unwrap();
        let feedback: Value = serde_json::from_str(retry.lines().last().unwrap()).unwrap();
        let replace = &feedback["update_example"]["$workflow_update"]["replace"];
        assert!(replace.get("/records/3").is_some() && replace.get("/records/5").is_some(), "{retry}");
        assert!(replace.get("/records").is_none());
        let mut first = create();
        first.bind("old", "writer", "prompt", Default::default());
        let error = first.submit(batch, false).unwrap_err();
        assert!(error.contains("/records/5"), "{error}");
        crate::step_journal::adopt(tmp.path(), "old", "new");
        let mut next = create();
        let note = next.bind("new", "writer", "prompt", Default::default()).unwrap();
        assert!(note.contains("/records/5"));
        let mut patch = json!({"$workflow_update":{"revision":0,"replace":{"/records/5":{
            "record":"article","key":"finish","title":"结束","question":"返回什么",
            "source":{"path":"b.c","symbol":"finish","start":1,"end":2}
        }}}});
        assert!(next.submit(&patch.to_string(), false).is_err());
        patch["$workflow_update"]["revision"] = json!(1);
        let result = next.submit(&patch.to_string(), false).unwrap();
        let outline = object(&result).unwrap();
        let chapters = &outline["parts"][0]["chapters"];
        assert_eq!(chapters[0]["articles"][0]["key"], "start");
        assert_eq!(chapters[1]["articles"][0]["key"], "finish");
        assert!(outline.get("records").is_none());
        assert_eq!(create().submit(&result, false).unwrap(), result);
        let valid = batch.replace(r#"{"record":"article","key":"broken""#,
            &patch["$workflow_update"]["replace"]["/records/5"].to_string());
        assert_eq!(create().submit(&valid, false).unwrap(), result);
        assert!(create().submit(valid.rsplit_once('\n').unwrap().0, false).is_err());
        assert!(create().submit(&format!("{valid}\n{{}}"), false).is_err());
        assert!(create().submit(&valid.replace("\"article\"", "\"wrong\""), false).is_err());
        assert_eq!(session("").submit(batch, false).unwrap(), batch);
    }

    #[test]
    fn resume_only_reuses_rejected_result_for_matching_input_and_speaker() {
        let tmp = tempfile::tempdir().unwrap();
        let create = || {
            let mut s =
                session("[output_contract.schema]\ntype='object'\nproperties.count.type='integer'");
            s.cwd = tmp.path().into();
            s
        };
        let mut first = create();
        first.bind("old", "a", "prompt", Default::default());
        assert!(first
            .submit(r#"{"count":"bad","rest":"keep"}"#, false)
            .is_err());
        crate::step_journal::adopt(tmp.path(), "old", "new");
        let mut next = create();
        assert!(next
            .bind("new", "a", "different", Default::default())
            .is_none());
        assert!(next
            .bind("new", "b", "prompt", Default::default())
            .is_none());
        let note = next.bind("new", "a", "prompt", Default::default()).unwrap();
        assert!(note.contains("revision") && note.contains("/count"));
        let feedback: Value = serde_json::from_str(note.lines().last().unwrap()).unwrap();
        assert_eq!(feedback["allowed_replace_paths"], json!(["/count"]));
        assert_eq!(feedback["issues"][0]["code"], "type");
        let answer = next
            .submit(
                r#"{"$workflow_update":{"revision":1,"replace":{"/count":7}}}"#,
                false,
            )
            .unwrap();
        assert_eq!(object(&answer).unwrap(), json!({"count":7,"rest":"keep"}));
        crate::step_journal::adopt(tmp.path(), "new", "last");
        assert!(create()
            .bind("last", "a", "prompt", Default::default())
            .is_none());
    }
}
