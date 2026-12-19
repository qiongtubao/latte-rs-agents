//! A repair is a transaction on one rejected draft. Only the engine assembles
//! the next full draft, which goes through the normal check and review gates.
use super::*;
use std::collections::HashMap;

// Render line identities for the model only. Keep the original material for
// validation, checkpoint replay, review stamps and publication.
pub(crate) fn numbered_source(raw: &str) -> Option<String> {
    let mut payload: Value = decode(raw).ok()?;
    let start = payload["start_line"].as_u64()?;
    for (offset, line) in payload["code"].as_array_mut()?.iter_mut().enumerate() {
        let number = start.checked_add(offset as u64)?;
        *line = json!({"line": number, "source": line.as_str()?});
    }
    compact(&payload["code"]).ok()
}

#[derive(Debug, Default)]
pub(super) struct Failure(BTreeMap<String, String>);

impl Failure {
    pub(super) fn add(&mut self, field: &str, reason: impl Into<String>) {
        self.0.entry(field.into()).or_insert_with(|| reason.into());
    }

    pub(super) fn finish(self) -> Result<(), Self> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(self)
        }
    }

    pub(super) fn reason(&self) -> String {
        self.0
            .iter()
            .map(|(field, reason)| format!("{field} {reason}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn rejection(&self) -> String {
        format!(
            "VERDICT: REJECT\nTARGETS: {}\n{}",
            json!(self.0.keys().collect::<Vec<_>>()),
            self.reason()
        )
    }
}

fn targets(feedback: &str) -> Result<Vec<String>, String> {
    let mut lines = feedback
        .lines()
        .filter_map(|s| s.trim().strip_prefix("TARGETS:"));
    let raw = lines
        .next()
        .ok_or("拒绝时必须用 TARGETS: 后接 JSON 数组列出待修字段")?;
    let fields: Vec<String> =
        serde_json::from_str(raw.trim()).map_err(|_| "TARGETS 必须是 JSON 字符串数组")?;
    if lines.next().is_some()
        || fields.is_empty()
        || fields.iter().collect::<BTreeSet<_>>().len() != fields.len()
    {
        return Err("只能给一行 TARGETS，至少指定一个字段，不要重复".into());
    }
    Ok(fields)
}

fn note_line(key: &str) -> Option<usize> {
    let raw = key.strip_prefix("notes.")?;
    raw.parse::<usize>().ok().filter(|n| n.to_string() == raw)
}

fn check_targets(fields: &[String], material: &Material, draft: &Value) -> Result<(), String> {
    let whole_terms = fields.iter().any(|key| key == "terms");
    for key in fields {
        if let Some(term) = key.strip_prefix("terms.") {
            if whole_terms {
                return Err("terms 与单个术语不能同时修订，请只选择一种范围".into());
            }
            // The suffix is one literal dictionary key, even when it contains dots.
            if !term.is_empty() && draft["terms"][term].is_string() {
                continue;
            }
            return Err(format!("术语 {term} 不存在，新增术语请指定 terms"));
        }
        if let Some(line) = note_line(key) {
            if (material.start_line..material.start_line + material.code.len()).contains(&line)
                || draft["notes"].get(line.to_string()).is_some()
            {
                continue;
            }
        } else if matches!(
            key.as_str(),
            "introduction"
                | "explanation"
                | "example_input"
                | "example_result"
                | "example_reason"
                | "recap"
                | "self_check"
                | "answer"
                | "terms"
        ) {
            if material
                .experiment
                .as_ref()
                .is_some_and(|e| match key.as_str() {
                    "example_input" => draft[key] == e.input,
                    "example_result" => draft[key] == e.result,
                    _ => false,
                })
            {
                return Err("实测输入输出为固定值，请修改推演或解释".into());
            }
            continue;
        }
        return Err(format!("无法定位待修字段 {key}，源码讲解用 notes.绝对行号"));
    }
    Ok(())
}

pub(super) fn check_rejection(response: &str, material: &str, draft: &str) -> Result<(), String> {
    check_targets(&targets(response)?, &decode(material)?, &decode(draft)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    base: String,
    changes: Vec<Change>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    target: String,
    value: Value,
}

pub(crate) struct Repair {
    before: Value,
    scope: Vec<String>,
    base: String,
    material: Material,
}

impl Repair {
    pub(crate) fn prepare(
        vars: &HashMap<String, String>,
        feedback: &str,
    ) -> Result<Option<Self>, String> {
        let raw = vars.get("article_draft").ok_or("修订缺少原始正文")?;
        // A syntactically incomplete first response has no editable snapshot.
        let Ok(draft) = decode::<Draft>(raw) else {
            return Ok(None);
        };
        let snapshot = vars.get("material").ok_or("修订缺少原始材料")?;
        let material: Material = decode(snapshot)?;
        let before = json!(draft);
        let scope = targets(feedback)?;
        check_targets(&scope, &material, &before)?;
        let hash = publication::sha256(compact(&(snapshot, raw, feedback))?.as_bytes());
        Ok(Some(Self {
            before,
            scope,
            base: hash[..24].to_owned(),
            material,
        }))
    }

    pub(crate) fn prompt(&self, material: &str) -> String {
        let mut selected = BTreeMap::new();
        for key in &self.scope {
            let old = match key.strip_prefix("notes.") {
                Some(line) => &self.before["notes"][line],
                None => match key.strip_prefix("terms.") {
                    Some(term) => &self.before["terms"][term],
                    None => &self.before[key],
                },
            };
            selected.insert(key, old);
        }
        format!(
            "只修订待修字段，逐项按反馈核对固定材料，未列出的内容由引擎保留。每个字段恰好提交一次。正文使用单行中文，不要反引号。terms 提交完整术语对象，terms.词条名 只提交该词条的释义字符串（删除该词条用 null），其他字段提交字符串，删除越界行讲解用 null。仅输出 JSON 补丁，禁止返回全文。\n材料：{material}\n待修字段：{}\n补丁格式：{}",
            json!(selected),
            json!({"base":self.base,"changes":self.scope.iter().map(|key| json!({"target":key,"value":"修订后的内容"})).collect::<Vec<_>>()})
        )
    }

    pub(crate) fn apply(&self, raw: &str) -> Result<String, String> {
        let patch: Patch = decode(raw)?;
        if patch.base != self.base {
            return Err("补丁版本不匹配，请原样复制 base".into());
        }
        let mut pending = self.scope.iter().collect::<BTreeSet<_>>();
        let mut next = self.before.clone();
        for Change { target, value } in patch.changes {
            if !pending.remove(&target) {
                return Err(format!("字段 {target} 重复或超出修订范围"));
            }
            let slot = if let Some(line) = target.strip_prefix("notes.") {
                &mut next["notes"][line]
            } else if let Some(term) = target.strip_prefix("terms.") {
                if value.is_null() {
                    next["terms"]
                        .as_object_mut()
                        .ok_or("术语表无效")?
                        .remove(term);
                    continue;
                }
                &mut next["terms"][term]
            } else {
                &mut next[&target]
            };
            if *slot == value {
                return Err(format!("{target} 没有变化"));
            }
            if value.is_null()
                && note_line(&target).is_some_and(|n| {
                    !(self.material.start_line..self.material.start_line + self.material.code.len())
                        .contains(&n)
                })
            {
                next["notes"].as_object_mut().unwrap().remove(&target[6..]);
            } else {
                *slot = value;
            }
        }
        if !pending.is_empty() {
            return Err(format!("缺少待修字段 {}", json!(pending)));
        }
        let text = compact(&next)?;
        let draft: Draft = decode(&text)?;
        article_contract::check_submission(&draft, &self.material)
            .map_err(|issue| issue.reason())?;
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> HashMap<String, String> {
        let text = "根据当前分支判断是否提前返回";
        let draft = json!({"terms":{"指针":"变量地址"},"notes":{"42":text,"43":text},"introduction":text,"explanation":text,
            "example_input":text,"example_result":text,"example_reason":text,"recap":text,"self_check":text,"answer":text});
        let m = json!({"revision":"abc","title":"分配","question":"什么时候返回","chapter_goal":"比较分支",
            "previous":[],"code":["if (x) return;","free(x);"],"start_line":42,"source_path":"a.c","symbol":"alloc"});
        HashMap::from([
            ("material".into(), m.to_string()),
            ("article_draft".into(), draft.to_string()),
        ])
    }

    #[test]
    fn exact_scope_is_atomic_and_bound_to_the_rejected_snapshot() {
        let mut vars = fixture();
        let feedback = "VERDICT: REJECT\nTARGETS: [\"notes.42\"]\n需要说明触发条件";
        let repair = Repair::prepare(&vars, feedback).unwrap().unwrap();
        let value = "输入非空时会直接返回调用者";
        let change = json!({"target":"notes.42","value":value});
        let patch = |changes: Value| json!({"base":repair.base,"changes":changes}).to_string();
        for bad in [
            json!([]),
            json!([change, change]),
            json!([change,{"target":"recap","value":value}]),
            json!([{"target":"notes.42","value":"实测已返回"}]),
            json!([{"target":"notes.42","value":repair.before["notes"]["42"]}]),
        ] {
            assert!(repair.apply(&patch(bad)).is_err());
        }
        let raw = patch(json!([change]));
        let mut expected = repair.before.clone();
        expected["notes"]["42"] = json!(value);
        assert_eq!(
            decode::<Value>(&repair.apply(&raw).unwrap()).unwrap(),
            expected
        );
        assert!(repair.apply(&expected.to_string()).is_err());
        vars.insert("article_draft".into(), expected.to_string());
        assert!(Repair::prepare(&vars, feedback)
            .unwrap()
            .unwrap()
            .apply(&raw)
            .is_err());
    }

    #[test]
    fn mechanical_repair_batches_missing_and_excess_notes_without_overwriting_other_fields() {
        let mut vars = fixture();
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        let m: Material = decode(&vars["material"]).unwrap();
        let note = draft.notes.remove(&42).unwrap();
        draft.notes.insert(55, note.clone());
        draft.recap.clear();
        let feedback = article_contract::check_submission(&draft, &m)
            .unwrap_err()
            .rejection();
        assert_eq!(
            targets(&feedback).unwrap(),
            ["notes.42", "notes.55", "recap"]
        );
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        let repair = Repair::prepare(&vars, &feedback).unwrap().unwrap();
        let patch = json!({"base":repair.base,"changes":[{"target":"notes.55","value":null},{"target":"notes.42","value":note},{"target":"recap","value":note}]});
        let merged = repair.apply(&patch.to_string()).unwrap();
        assert_eq!(
            decode::<Value>(&merged).unwrap(),
            decode::<Value>(&fixture()["article_draft"]).unwrap()
        );
    }

    #[test]
    fn prompts_bind_absolute_lines_even_across_blank_lines() {
        let raw = json!({"start_line":2800,"code":[" * foo","", " * bar"],
            "supporting_evidence":[{"code":["other"]}]});
        let view: Value = decode(&numbered_source(&raw.to_string()).unwrap()).unwrap();
        assert_eq!(view[2],json!({"line":2802,"source":" * bar"}));
        assert_eq!(view[1],json!({"line":2801,"source":""}));
        assert_eq!(view.as_array().unwrap().len(), 3);
    }

    #[test]
    fn review_can_fix_one_literal_term_without_replacing_the_glossary() {
        let mut vars = fixture();
        let mut before: Value = decode(&vars["article_draft"]).unwrap();
        before["terms"]["arena_malloc"] = json!("原始解释");
        before["terms"]["a.b"] = json!("待删除词条");
        vars.insert("article_draft".into(), before.to_string());
        let feedback = r#"TARGETS: ["terms.arena_malloc","terms.a.b"]"#;
        check_rejection(feedback, &vars["material"], &vars["article_draft"]).unwrap();
        let repair = Repair::prepare(&vars, feedback).unwrap().unwrap();
        assert!(repair.prompt("").contains("原始解释"));
        let changes = json!([{"target":"terms.arena_malloc","value":"从指定区域分配内存"},{"target":"terms.a.b","value":null}]);
        let patch = json!({"base":repair.base,"changes":changes});
        let after: Value = decode(&repair.apply(&patch.to_string()).unwrap()).unwrap();
        before["terms"]["arena_malloc"] = json!("从指定区域分配内存");
        before["terms"].as_object_mut().unwrap().remove("a.b");
        assert_eq!(after, before);
    }

    #[test]
    fn invalid_review_targets_cannot_widen_scope() {
        let vars = fixture();
        for field in [
            "[]",
            r#"["terms.不存在"]"#,
            r#"["terms","terms.指针"]"#,
            r#"["terms."]"#,
            r#"["notes"]"#,
            r#"["notes.99"]"#,
            r#"["notes.042"]"#,
            r#"["notes.42","notes.42"]"#,
            r#"["_write_inputs"]"#,
        ] {
            assert!(check_rejection(
                &format!("TARGETS: {field}"),
                &vars["material"],
                &vars["article_draft"]
            )
            .is_err());
        }
    }
}
