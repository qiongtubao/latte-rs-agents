//! Reuse the serial draft checkpoint log without publishing partial articles.
use super::*;
use crate::code2book::article_batches::{Batch, Output};

// A board redispatch creates a new run, unlike an explicit resume. Look
// only at the newest attempt for the same article. This is a cache lookup,
// never permission to replay a tool, review decision or publication.
pub(super) fn previous_prefix(cwd: &Path, current: &str, topic: &str) -> Option<Vec<BatchReceipt>> {
    use std::io::{BufRead, BufReader, Read};

    if topic.trim().starts_with("--force ") {
        return None;
    }
    let output = crate::code2book::article_output_path(topic)?;
    let name = crate::code2book::ARTICLE_WORKFLOW;
    let prefix = format!("wf-{name}-");
    let timestamp = |id: &str| id.strip_prefix(&prefix)?.parse::<u128>().ok();
    let before = timestamp(current)?;
    let mut recent = BTreeSet::new();
    for entry in std::fs::read_dir(checkpoint_dir(cwd)).ok()?.flatten() {
        let file = entry.file_name();
        let Some(id) = file.to_str().and_then(|f| f.strip_suffix(".jsonl")) else {
            continue;
        };
        let Some(time) = timestamp(id).filter(|t| *t < before) else {
            continue;
        };
        recent.insert((time, id.to_owned()));
        if recent.len() > 64 {
            recent.pop_first();
        }
    }
    for (_, id) in recent.into_iter().rev() {
        let path = checkpoint_path(cwd, &id);
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mut line = String::new();
        let file = std::fs::File::open(&path).ok()?;
        BufReader::new(file.take(64 * 1024))
            .read_line(&mut line)
            .ok()?;
        let Ok(CheckpointRecord::Meta {
            wf_id,
            workflow_name,
            topic: prior,
            ..
        }) = serde_json::from_str(&line)
        else {
            continue;
        };
        if crate::code2book::article_output_path(&prior).as_ref() != Some(&output) {
            continue;
        }
        if wf_id != id
            || workflow_name != name
            || prior.trim().starts_with("--force ")
            || meta.len() > 4 * 1024 * 1024
            || retirement_path(cwd, &id).exists()
        {
            return None;
        }
        let state = load_checkpoint(cwd, &id).ok()?;
        if state.topic != prior || state.workflow_name != name {
            return None;
        }
        let failure = state.last_failure.as_ref()?.step_id.as_deref()?;
        if failure == "write" && !state.completed.iter().any(|(step, _, _)| step == "write") {
            let saved = state.units.get(&UnitStream::Draft);
            return (!saved.is_empty()).then(|| saved.to_vec());
        }
        if matches!(failure, "review" | "write") {
            return rejected_draft(&state.completed).map(|receipt| vec![receipt]);
        }
        return None;
    }
    None
}

// A rejected draft is an unfinished write, not a completed step in the new
// run. Keep its input and rejection together so a second interruption can
// replay the same repair without inheriting any verdict or loop counters.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RejectedDraft {
    draft: String,
    feedback: String,
}

fn rejected_draft(steps: &[(String, Option<String>, String)]) -> Option<BatchReceipt> {
    let ((review, verdict, feedback), before) = steps.split_last()?;
    let before = match before {
        [rest @ .., (id, Some(key), _)] if id == "points" && key == "point_attempt" => rest,
        _ => before,
    };
    let before = match before {
        [rest @ .., (id, Some(key), _)] if id == "reader" && key == "reader_attempt" => rest,
        _ => before,
    };
    let [
        (load, input, material),
        ..,
        (write, output, draft),
        (check, checked, result),
    ] = before
    else {
        return None;
    };
    if load != "evidence"
        || input.as_deref() != Some("material")
        || write != "write"
        || output.as_deref() != Some("article_draft")
        || check != "check"
        || checked.as_deref() != Some("article_check")
        || review != "review"
        || verdict.as_deref() != Some("article_review")
        || parse_verdict_field(result, "VERDICT", &["PASS"]).is_err()
        || parse_verdict_field(feedback, "VERDICT", &["REJECT"]).is_err()
    {
        return None;
    }
    let response = serde_json::to_string(&RejectedDraft {
        draft: draft.clone(),
        feedback: feedback.clone(),
    })
    .ok()?;
    Some(BatchReceipt {
        digest: repair_digest(material, &response),
        response,
    })
}

fn repair_digest(material: &str, response: &str) -> Vec<u8> {
    let mut digest = b"article-repair-v1".to_vec();
    digest.extend(nested_input_digest(material, response));
    digest
}

pub(super) fn restore_repair(
    saved: &[BatchReceipt],
    material: &str,
) -> Option<(crate::code2book::article_repair::Repair, String)> {
    let [receipt] = saved else { return None };
    if receipt.digest != repair_digest(material, &receipt.response) {
        return None;
    }
    let seed: RejectedDraft = serde_json::from_str(&receipt.response).ok()?;
    let repair = crate::code2book::article_repair::Repair::from_rejection(
        material,
        &seed.draft,
        &seed.feedback,
    )?;
    Some((repair, seed.feedback))
}

pub(super) enum Progress {
    Complete(String),
    Continue(usize, BatchReceipt, String),
}

pub(super) struct Writing {
    pub batch: Arc<Batch>,
    pub reviewer: String,
    pub index: usize,
    digest: Vec<u8>,
    binding: Vec<u8>,
}

impl Writing {
    #[cfg(test)]
    fn start(
        step: &WorkflowStepDef,
        vars: &HashMap<String, String>,
        speaker: &str,
        saved: &[BatchReceipt],
    ) -> Result<(Self, String), String> {
        Self::start_with_prior(step, vars, speaker, saved, None, "reviewer")
    }

    pub fn start_with_prior(
        step: &WorkflowStepDef,
        vars: &HashMap<String, String>,
        speaker: &str,
        saved: &[BatchReceipt],
        prior: Option<crate::code2book::article_batches::Prior>,
        reviewer: &str,
    ) -> Result<(Self, String), String> {
        let material = vars.get("material").ok_or("分批写作缺少文章材料")?;
        let batch = Batch::start(material, step, prior)?;
        let mut state = Self {
            batch,
            reviewer: reviewer.to_owned(),
            index: 0,
            digest: Vec::new(),
            // The compact notes prompt omits most of the material. Bind
            // replay to the full input, even if the visible lines are equal.
            binding: nested_input_digest(material, step.task_text()),
        };
        let mut prompt = state.render(step, vars, speaker);
        for receipt in saved {
            if !receipt.digest.starts_with(&state.digest) {
                break;
            }
            let Ok(Output::Next(next)) = state.receive(&receipt.response) else {
                break;
            };
            if Self::receipt_digest(state.digest.clone(), &next, &receipt.response) != receipt.digest {
                break;
            }
            state.batch = next;
            state.index += 1;
            prompt = state.render(step, vars, speaker);
        }
        Ok((state, prompt))
    }

    // Distinguish an intentional partial checkpoint from a legacy complete
    // batch that fails a newer validator. Never reinterpret the latter.
    fn receipt_digest(mut digest: Vec<u8>, next: &Batch, raw: &str) -> Vec<u8> {
        if next.has_section_receipt() {
            digest.extend(nested_input_digest("article-section-v1", raw));
        }
        if next.retrying_notes() {
            digest.extend(nested_input_digest("article-partial-notes-v1", raw));
        }
        digest
    }

    fn render(
        &mut self,
        step: &WorkflowStepDef,
        vars: &HashMap<String, String>,
        speaker: &str,
    ) -> String {
        let instruction = self.batch.instruction();
        let prompt = if let Some(task) = self.batch.section_prompt() {
            task
        } else if let Some(body) = self.batch.callback_body() {
            body
        } else if self.batch.notes_only() || self.batch.framing_only() || self.batch.writing_point() {
            instruction
        } else {
            interpolate_workflow(step.task_text(), |key| match key {
                "article_batch" => Some(instruction.as_str()),
                "material" => self
                    .batch
                    .local_context()
                    .or_else(|| vars.get(key).map(String::as_str)),
                _ => vars.get(key).map(String::as_str),
            })
        };
        let prompt = self.batch.join_sections(prompt);
        let role = if self.batch.reviewing_sections() { &self.reviewer } else { speaker };
        self.digest = nested_input_digest(&prompt, role);
        self.digest.extend_from_slice(&self.binding);
        prompt
    }

    // A stopped batch is never dispatched to a model. Only the stored
    // edit supplied by the workflow (or its verified receipt) can advance it.
    fn receive(&self, raw: &str) -> Result<Output, String> {
        if self.batch.section_stop().is_some() {
            self.batch.apply_manual(raw)
        } else {
            self.batch.accept(raw)
        }
    }

    pub fn advance(
        &mut self,
        raw: &str,
        step: &WorkflowStepDef,
        vars: &HashMap<String, String>,
        speaker: &str,
    ) -> Result<Progress, String> {
        match self.receive(raw)? {
            Output::Complete(draft) => Ok(Progress::Complete(draft)),
            Output::Next(next) => {
                let index = self.index;
                let receipt = BatchReceipt {
                    digest: Self::receipt_digest(std::mem::take(&mut self.digest), &next, raw),
                    response: raw.into(),
                };
                self.batch = next;
                self.index += 1;
                Ok(Progress::Continue(
                    index,
                    receipt,
                    self.render(step, vars, speaker),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn vars(count: usize) -> HashMap<String, String> {
        HashMap::from([(
            "material".into(),
            json!({
                "revision":"abc","title":"分配","question":"何时释放","chapter_goal":"比较分支",
                "previous":[],"code":vec!["free(x);"; count],
                "start_line":40,"source_path":"a.c","symbol":"alloc","_write_inputs":"old"
            })
            .to_string(),
        )])
    }

    fn workflow() -> WorkflowDef {
        toml::from_str(
            r#"
name = "code2book_write_article"
[[steps]]
id = "write"
role = "tech_writer"
task = "材料 {{material}} 批次 {{article_batch}}"
"#,
        )
        .unwrap()
    }

    fn notes(lines: impl IntoIterator<Item = usize>) -> String {
        json!({"notes":lines.into_iter().map(|line|json!({"line":line,"text":"释放当前对象"})).collect::<Vec<_>>()}).to_string()
    }

    #[test]
    fn section_receipts_bind_quotes_and_resume_only_pending_checks() {
        let wf = workflow();
        let step = &wf.steps[0];
        let mut vars = vars(2);
        let mut payload: serde_json::Value = serde_json::from_str(&vars["material"]).unwrap();
        payload["teaching_plan"] =
            json!({"scope":{"checks":["如何释放？","否则何时释放？"],"ranges":[[40,40],[41,41]]}});
        vars.insert("material".into(), payload.to_string());
        let start = |saved: &[BatchReceipt]| Writing::start(step, &vars, "writer", saved).unwrap();
        let (mut state, _) = start(&[]);
        let mut saved = Vec::new();
        let text = "验证当前返回值与源码是否一致";
        let example = json!({"example_input":text,"example_result":text,"example_reason":text});
        let first = json!({"step":1,"line":40,"quote":"free(x);","condition":"第一次调用时","explanation":"释放当前对象。"});
        for raw in [notes([40, 41]), example.to_string(), first.to_string()] {
            let Progress::Continue(_, receipt, _) = state.advance(&raw, step, &vars, "writer").unwrap()
            else {
                panic!()
            };
            saved.push(receipt);
        }
        let pass=|n:usize,quote:&str|json!({"rows":[{"step":n,"label":"pass","premise":"第一次调用时","result":quote,"reason":"前提和结果均有依据。"}]}).to_string();
        {
            let mut replay = saved.clone();
            let (mut blocked, _) = start(&replay);
            let unsure = json!({"rows":[{"step":1,"label":"unsure","premise":"","result":"","reason":"需要核对调用前提。"}]});
            let Progress::Continue(_, receipt, _) = blocked
                .advance(&unsure.to_string(), step, &vars, "writer").unwrap()
            else { panic!() };
            replay.push(receipt);
            let (mut blocked, _) = start(&replay);
            assert!(blocked.batch.section_stop().is_some());
            let mut edit = json!({"condition":"第一次调用时","explanation":"释放当前对象。"});
            assert!(blocked.advance(&edit.to_string(), step, &vars, "writer").is_err());
            edit["explanation"] = json!("释放当前调用传入的对象。");
            let Progress::Continue(_, receipt, review) = blocked
                .advance(&edit.to_string(), step, &vars, "writer").unwrap()
            else { panic!() };
            assert!(review.contains("分段语义审核 · 第 1 段"));
            assert!(review.contains("释放当前调用传入的对象。"));
            assert!(review.contains("free(x);"));
            replay.push(receipt);
            assert_eq!(start(&replay).1, review);
        }
        let (mut reviewing, prompt)=start(&saved);
        assert!(prompt.contains("分段语义审核 · 第 1 段"));
        assert!(reviewing.advance(&pass(1,"不存在的引文"),step,&vars,"writer").is_err());
        let Progress::Continue(_,receipt,_)=reviewing.advance(&pass(1,"释放当前对象"),step,&vars,"writer").unwrap() else{panic!()};
        saved.push(receipt);
        let (changed,_) = Writing::start_with_prior(step,&vars,"writer",&saved,None,"another_reviewer").unwrap();
        assert_eq!(changed.index,3);
        let (mut resumed, prompt) = start(&saved);
        assert!(prompt.contains("篇内分步写作 2/2") && !prompt.contains("释放当前对象。"));
        assert_eq!(resumed.index, 4);
        let mut bad = first.clone();
        bad["step"] = json!(2);
        assert!(
            resumed
                .advance(&bad.to_string(), step, &vars, "writer")
                .err()
                .unwrap()
                .contains("range")
        );
        bad["line"] = json!(41);
        assert!(
            resumed
                .advance(&bad.to_string(), step, &vars, "writer")
                .err()
                .unwrap()
                .contains("相同")
        );
        assert_eq!(resumed.index, 4);
        bad["explanation"] = json!("另一路径也释放对象。");
        let Progress::Continue(_, receipt, audit) = resumed
            .advance(&bad.to_string(), step, &vars, "writer")
            .unwrap()
        else {
            panic!()
        };
        saved.push(receipt);
        assert!(audit.contains("分段语义审核 · 第 2 段"));
        assert!(!audit.contains("释放当前对象。"));
        let Progress::Continue(_, receipt, joined) = resumed
            .advance(&pass(2,"另一路径也释放对象"), step, &vars, "writer")
            .unwrap() else { panic!() };
        assert!(
            joined.contains("篇内合稿")
                && joined.contains("释放当前对象。")
                && joined.contains("另一路径也释放对象。")
        );
        saved.push(receipt);
        assert_eq!(start(&saved).1, joined);
        saved[2].response = saved[2].response.replace("释放当前对象", "改变本段措辞");
        assert_eq!(start(&saved).0.index, 2);
    }

    #[test]
    fn point_checkpoints_only_reopen_the_unfinished_claim() {
        let wf = workflow();
        let step = &wf.steps[0];
        let mut material = crate::code2book::points::tests::writing_material();
        material["enclosing_signature"] = json!({"line":41, "declaration":"alloc(size_t size)"});
        let vars = HashMap::from([("material".into(), material.to_string())]);
        let start = |saved: &[BatchReceipt]| Writing::start(step, &vars, "writer", saved).unwrap();
        let (mut writing, prompt) = start(&[]);
        assert!(prompt.contains("只写 arguments") && !prompt.contains("return fn_ptr"), "{prompt}");
        assert!(prompt.contains("alloc(size_t size)") && prompt.contains("接收该地址的是 dispatch"));
        let args = json!({"example_input":"调用 alloc(64) 请求分配。",
            "example_reason":"实参是 size 的值 64 和函数 slow 的地址，取地址不会执行 slow。"});
        let mut bad = args.clone();
        bad["example_reason"] = json!("先求 size 再取 &slow。");
        assert!(writing.advance(&bad.to_string(), step, &vars, "writer").is_err());
        let Progress::Continue(0, first, result_prompt) =
            writing.advance(&args.to_string(), step, &vars, "writer").unwrap()
        else { panic!() };
        assert!(result_prompt.contains("只写 result") && !result_prompt.contains("return ret;"));
        let (mut resumed, prompt) = start(std::slice::from_ref(&first));
        assert_eq!(prompt, result_prompt);
        let mut result = json!({"example_result":"若 dispatch 返回 NULL，随后再调用 slow。"});
        assert!(resumed.advance(&result.to_string(), step, &vars, "writer").is_err());
        result["example_result"] = json!("alloc 原样交回 dispatch 返回的结果。");
        let mut extra = result.clone();
        extra["example_input"] = json!("另一个调用");
        assert!(resumed.advance(&extra.to_string(), step, &vars, "writer").is_err());
        let Progress::Continue(1, second, body) =
            resumed.advance(&result.to_string(), step, &vars, "writer").unwrap()
        else { panic!() };
        assert!(body.contains("只写 dispatch") && body.contains("return ret;"));
        assert!(body.contains(args["example_reason"].as_str().unwrap()));
        assert_eq!(start(&[first, second]).1, body);
    }

    #[test]
    fn reader_questions_resume_from_accepted_batches_only() {
        let wf = workflow();
        let step = &wf.steps[0];
        let vars = vars(1);
        let start = |saved: &[BatchReceipt]| Writing::start(step, &vars, "writer", saved).unwrap();
        let (mut writing, _) = start(&[]);
        let mut batch: serde_json::Value = serde_json::from_str(&notes([40])).unwrap();
        batch["reader_questions"] = json!(["这不是一个问题"]);
        assert!(writing.advance(&batch.to_string(), step, &vars, "writer").is_err());
        let question = "释放后还能使用对象吗？";
        batch["reader_questions"] = json!([question,question]);
        let Progress::Continue(0, receipt, prompt) =
            writing.advance(&batch.to_string(), step, &vars, "writer").unwrap()
        else { panic!() };
        assert_eq!(prompt.matches(question).count(), 1);
        assert!(!prompt.contains("这不是一个问题"));
        assert_eq!(start(&[receipt]).1, prompt);
    }

    #[test]
    fn note_repair_uses_submitted_order_and_reports_all_bad_rows() {
        let wf = workflow();
        let (writing, _) = Writing::start(&wf.steps[0], &vars(3), "writer", &[]).unwrap();
        let mut batch: serde_json::Value = serde_json::from_str(&notes([42, 40, 41])).unwrap();
        batch["notes"][1]["text"] = json!("invalid");
        batch["notes"][0]["text"] = json!("only English");
        batch["notes"][2]["text"] = json!("这段解释只在条件满足时成立。".repeat(2));
        let error = writing.batch.accept_checked(&batch.to_string()).err().unwrap();
        assert_eq!(error.issues.len(), 3);
        assert_eq!(error.issues[0].path, "/notes/0/text");
        assert!(error.issues[0].message.contains("notes.42"));
        assert_eq!(error.issues[2].path, "/notes/2/text");
        assert!(error.issues[2].message.contains("notes.41"));
    }

    #[test]
    fn mixed_notes_resume_only_the_failed_rows_and_freeze_valid_siblings() {
        let wf = workflow();
        let step = &wf.steps[0];
        let vars = vars(3);
        let start = |saved: &[BatchReceipt]| Writing::start(step, &vars, "writer", saved).unwrap();
        let (mut writing, _) = start(&[]);
        let mixed = notes([42, 40, 41]).replacen("释放当前对象", "invalid", 1);
        let Progress::Continue(0, receipt, retry) =
            writing.advance(&mixed, step, &vars, "writer").unwrap()
        else { panic!() };
        let request = retry.split_once("本批 JSON 格式：").unwrap().1;
        let rows: serde_json::Value = serde_json::from_str(request).unwrap();
        assert_eq!(rows["notes"].as_array().unwrap().len(), 1);
        assert_eq!(rows["notes"][0]["line"], 42);
        let (mut resumed, prompt) = start(std::slice::from_ref(&receipt));
        assert_eq!(resumed.index, 1);
        assert_eq!(prompt, retry);
        assert!(resumed.advance(&mixed, step, &vars, "writer").is_err());
        assert_eq!(resumed.index, 1);
        let echo = notes([40, 41, 42]).replace("释放当前对象", "这里是新讲解");
        let Progress::Continue(1, next, example) =
            resumed.advance(&echo, step, &vars, "writer").unwrap()
        else { panic!() };
        assert_eq!(example.matches("释放当前对象").count(), 2);
        assert_eq!(example.matches("这里是新讲解").count(), 1);
        assert!(!resumed.batch.retrying_notes());
        let mut saved = [receipt, next];
        assert_eq!(start(&saved).0.index, 2);
        saved[0].response = mixed.replace("invalid", "changed");
        assert_eq!(start(&saved).0.index, 0);
    }

    #[test]
    fn redispatch_uses_only_the_latest_failed_write_for_the_same_article() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let name = crate::code2book::ARTICLE_WORKFLOW;
        let id = |n| format!("wf-{name}-{n}");
        let topic = "book/ch/article";
        let board = "[任务 LAT-1] 写文章\n描述：@book-article book/ch/article";
        let log = |n, t: &str| CheckpointLog::new(cwd, &id(n), name, t, vec![], None);
        let original = log(1, board);
        let receipt = BatchReceipt {
            digest: vec![1],
            response: "saved".into(),
        };
        original
            .accept_unit(&UnitStream::Draft, 0, receipt)
            .unwrap();
        assert!(previous_prefix(cwd, &id(2), topic).is_none());
        original
            .record_failure(Some("write"), None, "timeout", None)
            .unwrap();
        let _other = log(2, "book/ch/other");
        assert_eq!(
            previous_prefix(cwd, &id(3), topic).unwrap()[0].response,
            "saved"
        );
        assert!(previous_prefix(cwd, &id(3), "--force book/ch/article").is_none());
        assert!(previous_prefix(cwd, &id(3), "book/ch/different").is_none());
        let newer = log(3, topic);
        newer
            .record_failure(Some("review"), None, "reject", None)
            .unwrap();
        assert!(previous_prefix(cwd, &id(4), topic).is_none());
    }

    #[test]
    fn rejected_draft_is_repaired_only_with_the_same_inputs_and_rechecked_after_interruption() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let name = crate::code2book::ARTICLE_WORKFLOW;
        let topic = "book/ch/article";
        let id = |n| format!("wf-{name}-{n}");
        let log = |n| CheckpointLog::new(cwd, &id(n), name, topic, vec![], None);
        let vars = crate::code2book::article_repair::tests::fixture();
        let material = &vars["material"];
        let draft = &vars["article_draft"];
        let feedback = "VERDICT: REJECT\nTARGETS: [\"answer\"]\n核实答案";
        let first = log(1);
        first
            .record_step("evidence", Some("material"), material)
            .unwrap();
        first
            .record_step("write", Some("article_draft"), draft)
            .unwrap();
        first
            .record_step("check", Some("article_check"), "VERDICT: PASS")
            .unwrap();
        first
            .record_step("review", Some("article_review"), feedback)
            .unwrap();
        first
            .record_failure(Some("review"), None, "exhausted", None)
            .unwrap();

        let saved = previous_prefix(cwd, &id(2), topic).unwrap();
        let (repair, note) = restore_repair(&saved, material).unwrap();
        assert_eq!(note, feedback);
        let direct = crate::code2book::article_repair::Repair::prepare(&vars, feedback)
            .unwrap()
            .unwrap();
        assert_eq!(repair.prompt(material), direct.prompt(material));
        assert!(restore_repair(&saved, &material.replace("abc", "def")).is_none());
        let mut tampered = saved.clone();
        tampered[0].response.push(' ');
        assert!(restore_repair(&tampered, material).is_none());
        let second = log(2);
        second
            .record_step("evidence", Some("material"), material)
            .unwrap();
        second
            .accept_unit(&UnitStream::Draft, 0, saved[0].clone())
            .unwrap();
        second
            .record_failure(Some("write"), None, "interrupted", None)
            .unwrap();
        let again = previous_prefix(cwd, &id(3), topic).unwrap();
        assert!(restore_repair(&again, material).is_some());
        let mut steps = load_checkpoint(cwd, &id(1)).unwrap().completed;
        let mut with_reader = steps.clone();
        with_reader.insert(3, ("reader".into(), Some("reader_attempt".into()), "{}".into()));
        assert!(rejected_draft(&with_reader).is_some());
        with_reader.insert(4, ("points".into(), Some("point_attempt".into()), "{}".into()));
        let resumed = rejected_draft(&with_reader).unwrap();
        assert_eq!(resumed.digest, saved[0].digest);
        assert_eq!(resumed.response, saved[0].response);
        steps[3].2 = "VERDICT: PASS".into();
        assert!(rejected_draft(&steps).is_none());
        steps[3].2 = "VERDICT: REJECT\nTARGETS: [\"notes.99\"]".into();
        assert!(restore_repair(&[rejected_draft(&steps).unwrap()], material).is_none());
        steps[2].2 = "VERDICT: REJECT".into();
        assert!(rejected_draft(&steps).is_none());
    }

    #[test]
    fn omitted_notes_resume_with_only_the_unverified_lines() {
        let wf = workflow();
        let step = &wf.steps[0];
        let vars = vars(10);
        let start = |saved: &[BatchReceipt]| Writing::start(step, &vars, "writer", saved).unwrap();
        let (mut writing, first) = start(&[]);
        let mixed = notes(40..47).replacen("释放当前对象", "invalid", 1);
        let Progress::Continue(0, mut receipt, retry) =
            writing.advance(&mixed, step, &vars, "writer").unwrap()
        else {
            panic!()
        };
        let request = retry.split_once("本批 JSON 格式：").unwrap().1;
        let rows: serde_json::Value = serde_json::from_str(request).unwrap();
        let lines: Vec<_> = rows["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["line"].as_u64().unwrap())
            .collect();
        assert_eq!(lines, [40, 47]);
        let (mut resumed, prompt) = start(std::slice::from_ref(&receipt));
        assert_eq!(prompt, retry);
        assert!(resumed.advance(&notes([41]), step, &vars, "writer").is_err());
        let Progress::Continue(1, next, prompt) =
            resumed.advance(&notes([40, 47]), step, &vars, "writer").unwrap()
        else {
            panic!()
        };
        assert_eq!(start(&[receipt.clone(), next]).1, prompt);
        receipt.response = notes(40..46);
        assert_eq!(start(&[receipt]).1, first);
    }

    #[test]
    fn only_a_valid_matching_prefix_is_restored() {
        let wf = workflow();
        let step = &wf.steps[0];
        let vars = vars(10);
        let (mut writing, first) = Writing::start(step, &vars, "writer", &[]).unwrap();
        assert!(!first.contains("_write_inputs"));
        for bad in [notes([]), notes(40..49), notes((40..48).chain([40]))] {
            assert!(writing.batch.accept(&bad).is_err());
        }
        let mut saved = Vec::new();
        for response in [notes(40..48), notes(48..50)] {
            let Progress::Continue(index, receipt, _) = writing
                .advance(&response, step, &vars, "writer")
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(index, saved.len());
            saved.push(receipt);
        }
        let (restored, example) = Writing::start(step, &vars, "writer", &saved).unwrap();
        assert_eq!(restored.index, 2);
        assert!(example.contains("example_reason"));
        assert_eq!(
            Writing::start(step, &vars, "different", &saved)
                .unwrap()
                .0
                .index,
            0
        );
        let mut changed = vars.clone();
        changed.insert("material".into(), vars["material"].replace("old", "new"));
        let (new, prompt) = Writing::start(step, &changed, "writer", &saved).unwrap();
        assert_eq!(first, prompt);
        assert_eq!(new.index, 0);
        // Old receipts with valid line identities still need content checks.
        saved[1].response = notes(48..50).replacen(
            "释放当前对象", &"只有引用计数归零才会释放当前对象。".repeat(2), 1,
        );
        let (restored, prompt) = Writing::start(step, &vars, "writer", &saved).unwrap();
        assert_eq!(restored.index, 1);
        assert!(prompt.contains("48"));
        saved[1].response = notes([40, 41]);
        assert_eq!(
            Writing::start(step, &vars, "writer", &saved)
                .unwrap()
                .0
                .index,
            1
        );
        saved[0].digest.clear();
        assert_eq!(
            Writing::start(step, &vars, "writer", &saved)
                .unwrap()
                .0
                .index,
            0
        );
    }

    #[test]
    fn dependent_body_is_checkpointed_and_only_framing_can_change() {
        let wf = workflow();
        let step = &wf.steps[0];
        let mut vars = vars(1);
        let mut payload: serde_json::Value = serde_json::from_str(&vars["material"]).unwrap();
        payload["article_contract"] = json!({"upstream":{"recaps":{"entry":"上游总结标识"}}});
        vars.insert("material".into(), payload.to_string());
        let (mut state, _) = Writing::start(step, &vars, "writer", &[]).unwrap();
        let text = "验证当前返回值与源码是否一致";
        let example = json!({"example_input":text,"example_result":text,"example_reason":text});
        let body =
            json!({"terms":{"指针":"内存地址"},"explanation":text,"self_check":text,"answer":text});
        let mut saved = Vec::new();
        for response in [notes([40]), example.to_string(), body.to_string()] {
            if state.index == 2 {
                for (field, invalid) in [
                    ("terms", json!({})),
                    ("answer", json!("短")),
                    ("answer", json!(text.repeat(3))),
                    ("terms", json!({"指针":text.repeat(3)})),
                    ("recap", json!(text)),
                ] {
                    let mut modified = body.clone();
                    modified[field] = invalid;
                    assert!(state.batch.accept(&modified.to_string()).is_err());
                }
            }
            let Progress::Continue(index, receipt, prompt) = state
                .advance(&response, step, &vars, "writer")
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(prompt.contains("上游总结标识"), state.index == 3);
            assert_eq!(index, saved.len());
            saved.push(receipt);
        }
        let (restored, prompt) = Writing::start(step, &vars, "writer", &saved).unwrap();
        assert_eq!(restored.index, 3);
        assert!(prompt.contains("上游总结标识") && !prompt.contains("free(x)"));
        let mut framing = json!({"introduction":text,"recap":text});
        for key in ["terms", "answer", "explanation", "example_result", "notes"] {
            framing[key] = json!("不要覆盖");
            assert!(restored.batch.accept(&framing.to_string()).is_err());
            framing.as_object_mut().unwrap().remove(key);
        }
        let Output::Complete(result) = restored.batch.accept(&framing.to_string()).unwrap() else {
            panic!()
        };
        let draft: serde_json::Value = serde_json::from_str(&result).unwrap();
        for (key, value) in body.as_object().unwrap() {
            assert_eq!(&draft[key], value);
        }
    }

    #[test]
    fn prose_cannot_replace_the_validated_example_or_notes() {
        let wf = workflow();
        let step = &wf.steps[0];
        let vars = vars(1);
        let (mut state, _) = Writing::start(step, &vars, "writer", &[]).unwrap();
        state
            .advance(&notes([40]), step, &vars, "writer")
            .unwrap();
        let text = "核对源码与返回结果是否一致";
        let example = json!({"example_input":text,"example_result":text,"example_reason":text});
        let mut bad = example.clone();
        bad["example_result"] = json!(text.repeat(3));
        assert!(state.batch.accept(&bad.to_string()).is_err());
        bad["example_result"] = json!("实测已经释放内存");
        assert!(state.batch.accept(&bad.to_string()).is_err());
        state
            .advance(&example.to_string(), step, &vars, "writer")
            .unwrap();
        let mut prose = json!({"introduction":text,"terms":{"对象":"分配的内存"},"explanation":text,
            "recap":text,"self_check":text,"answer":text});
        for key in ["notes", "example_result"] {
            prose[key] = json!("不允许覆盖");
            assert!(state.batch.accept(&prose.to_string()).is_err());
            prose.as_object_mut().unwrap().remove(key);
        }
        let mut misplaced = prose.clone();
        misplaced["introduction"] = json!("上一章我们跟着一次调用走到了入口");
        assert!(matches!(state.batch.accept(&misplaced.to_string()), Err(e) if e.contains("章节相邻")));
        let mut echoed = prose.clone();
        for field in ["example_input", "example_result", "example_reason"] {
            echoed[field] = json!("这段重复提交的推演不应覆盖原稿");
        }
        let Output::Complete(completed) = state.batch.accept(&echoed.to_string()).unwrap() else {
            panic!("valid prose should not require another model call")
        };
        let merged: serde_json::Value = serde_json::from_str(&completed).unwrap();
        for field in ["example_input", "example_result", "example_reason"] {
            assert_eq!(merged[field], example[field]);
        }
        assert_eq!(merged["explanation"], prose["explanation"]);
        assert_eq!(merged["notes"]["40"], "释放当前对象");
        for (field, invalid) in [
            ("example_input", json!(null)), ("example_result", json!(true)),
            ("answer", json!("短")), ("extra", json!("未知字段")),
        ] {
            let mut bad = echoed.clone();
            bad[field] = invalid;
            assert!(state.batch.accept(&bad.to_string()).is_err());
        }
        for missing in ["introduction", "recap"] {
            let mut partial = prose.clone();
            partial.as_object_mut().unwrap().remove(missing);
            let Output::Next(next) = state.batch.accept(&partial.to_string()).unwrap() else {
                panic!("incomplete framing must never publish")
            };
            assert!(next.framing_only());
            assert!(next.accept(&partial.to_string()).is_err());
            assert!(next.accept(&json!({"recap":text}).to_string()).is_err());
            let frame = json!({"introduction":text,"recap":text});
            let Output::Complete(completed) = next.accept(&frame.to_string()).unwrap() else {
                panic!("framing must complete the article")
            };
            let draft: serde_json::Value = serde_json::from_str(&completed).unwrap();
            assert_eq!(draft["example_result"], text);
            assert_eq!(draft["terms"], prose["terms"]);
            partial["terms"] = json!({});
            assert!(state.batch.accept(&partial.to_string()).is_err());
        }
        prose["explanation"] = json!("先确认输入。\r\n   再按分支核对返回值。");
        let Output::Complete(raw) = state.batch.accept(&prose.to_string()).unwrap() else {
            panic!()
        };
        let result: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(result["explanation"],"先确认输入。 再按分支核对返回值。");
        assert_eq!(result["notes"]["40"], "释放当前对象");
        assert_eq!(result["example_result"], text);
    }
}
