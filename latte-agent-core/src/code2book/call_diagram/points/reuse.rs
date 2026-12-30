//! Only replay observations. A fresh article verdict and comparison still
//! decide publication, even when every observation was reusable.
use super::*;
use crate::workflow::{WorkflowDef, WorkflowStepDef};
use std::collections::HashMap;

pub(crate) enum Plan {
    Complete(String),
    Partial {
        step: Box<WorkflowStepDef>,
        prompt: String,
        held: Value,
        request: Value,
    },
}

pub(crate) async fn prepare(
    cwd: &Path,
    topic: &str,
    step: &WorkflowStepDef,
    vars: &HashMap<String, String>,
) -> Option<Plan> {
    if topic.trim().starts_with("--force ") {
        return None;
    }
    let raw = vars.get("material")?;
    let payload: Value = decode(raw).ok()?;
    payload.get("point_plan")?;
    if payload["_article_base"].as_str()? == "absent" {
        return None;
    }
    // Custom steps may depend on additional fields or require fresh work.
    let builtin: WorkflowDef = toml::from_str(include_str!(
        "../../../../../config/workflows/code2book_write_article.toml"
    ))
    .ok()?;
    let expected = builtin.steps.iter().find(|s| s.id == step.id)?;
    if json!(expected) != json!(step) {
        return None;
    }
    let (root, topic, input) = (cwd.to_owned(), topic.to_owned(), raw.clone());
    let receipt =
        tokio::task::spawn_blocking(move || article_batches::prior_receipt(&root, &topic, &input))
            .await
            .ok()?
            .ok()??;
    if payload["_write_inputs"].as_str()? != receipt["_write_inputs"].as_str()? {
        return None;
    }
    let m: Material = decode(raw).ok()?;
    let before: Draft = serde_json::from_value(receipt.clone()).ok()?;
    if receipt["_approval_sha256"] != publication::approval(&m, &before).ok()? {
        return None;
    }
    let draft: Draft = decode(vars.get("article_draft")?).ok()?;
    let blocks = &receipt["_blocks"];
    if step.id == "reader" {
        let response = blocks["reader_check"]["response"].as_str()?;
        let current = reader::cache(&m, &draft, response)?;
        return (current == blocks["reader_check"]).then(|| Plan::Complete(response.into()));
    }
    project(
        step,
        &packet(&m, &before)?,
        packet(&m, &draft)?,
        &blocks["point_checks"],
    )
}

fn project(
    step: &WorkflowStepDef,
    old: &Value,
    mut current: Value,
    checks: &Value,
) -> Option<Plan> {
    if checks["packet_id"].as_str()? != old["packet_id"].as_str()? {
        return None;
    }
    let mut held = json!({"packet_id":current["packet_id"]});
    let mut pending = Vec::new();
    for (id, field) in TARGETS {
        let row = &checks[id];
        if old["points"][id] == current["points"][id]
            && row["field"] == field
            && row["status"] == "supported"
            && valid_check(
                &current["points"][id],
                row["quote"].as_str()?,
                row["why"].as_str()?,
            )
        {
            held[id] = json!({"status":"supported","quote":row["quote"],"why":row["why"]});
            current["points"].as_object_mut()?.remove(id);
        } else {
            pending.push(id);
        }
    }
    if pending.len() == TARGETS.len() {
        return None;
    }
    if pending.is_empty() {
        return Some(Plan::Complete(compact(&held).ok()?));
    }

    // Bind partial replies to both the full candidate and the requested subset.
    let digest = publication::sha256(compact(&("point-delta-v1", &current)).ok()?.as_bytes());
    current["packet_id"] = json!(&digest[..20]);
    let mut scoped = step.clone();
    let schema = scoped.output_contract.schema.as_mut()?;
    schema["properties"]
        .as_object_mut()?
        .retain(|k, _| held.get(k).is_none() || k == "packet_id");
    schema["required"]
        .as_array_mut()?
        .retain(|k| k == "packet_id" || pending.iter().any(|id| k == *id));
    let prompt = step
        .task_text()
        .replace("arguments、dispatch、result", &pending.join("、"))
        .replace("{{point_inputs}}", &compact(&current).ok()?);
    Some(Plan::Partial {
        step: Box::new(scoped),
        prompt,
        held,
        request: current,
    })
}

impl Plan {
    pub(crate) fn merge(&self, raw: &str) -> Result<String, String> {
        let Self::Partial { held, request, .. } = self else {
            return Err("无需再次审核".into());
        };
        let response: Value = decode(raw)?;
        if response["packet_id"] != request["packet_id"] {
            return Err("知识点局部审核编号不匹配".into());
        }
        let mut report = held.clone();
        for (id, _) in TARGETS {
            if request["points"].get(id).is_some() {
                report[id] = response.get(id).ok_or("缺少本轮知识点")?.clone();
            } else if response.get(id).is_some() {
                return Err("不能覆盖已核实的知识点".into());
            }
        }
        compact(&report)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::fixture;
    use super::*;

    fn point_step() -> WorkflowStepDef {
        let workflow: WorkflowDef = toml::from_str(include_str!(
            "../../../../../config/workflows/code2book_write_article.toml"
        ))
        .unwrap();
        workflow
            .steps
            .into_iter()
            .find(|s| s.id == "points")
            .unwrap()
    }

    fn supported(packet: &Value) -> Value {
        let mut report = json!({"packet_id":packet["packet_id"]});
        for (id, _) in TARGETS {
            report[id] = json!({"status":"supported","quote":packet["points"][id]["text"],"why":"固定源码可以确认"});
        }
        verify(packet, &report.to_string())
    }

    #[test]
    fn framing_reuses_checks_but_dispatch_changes_reopen_only_the_explanation() {
        let (m, mut d) = fixture();
        let step = point_step();
        let old = packet(&m, &d).unwrap();
        let checks = supported(&old);
        d.introduction = "新的开场问题？".into();
        let Plan::Complete(raw) = project(&step, &old, packet(&m, &d).unwrap(), &checks).unwrap()
        else {
            panic!()
        };
        assert_eq!(verify(&old, &raw), checks);
        d.explanation = "仅当分支需要时才调用备用函数。".into();
        let current = packet(&m, &d).unwrap();
        let plan = project(&step, &old, current.clone(), &checks).unwrap();
        let Plan::Partial {
            step,
            request,
            prompt,
            ..
        } = &plan
        else {
            panic!()
        };
        assert!(
            prompt.contains(&d.explanation)
                && !prompt.contains(&d.example_reason)
                && !prompt.contains(&d.example_result)
        );
        let schema = step.output_contract.schema.as_ref().unwrap();
        assert_eq!(schema["required"], json!(["packet_id", "dispatch"]));
        assert_eq!(schema["properties"].as_object().unwrap().len(), 2);
        let mut reply = json!({"packet_id":request["packet_id"],"dispatch":{"quote":d.explanation,"status":"uncertain","why":"触发条件未给出"}});
        let merged = plan.merge(&reply.to_string()).unwrap();
        let out = verify(&current, &merged);
        assert_eq!(out["arguments"], checks["arguments"]);
        assert_eq!(out["result"], checks["result"]);
        assert_eq!(out["dispatch"]["status"], "uncertain");
        reply["packet_id"] = old["packet_id"].clone();
        assert!(plan.merge(&reply.to_string()).is_err());
        reply["packet_id"] = request["packet_id"].clone();
        reply["result"] = json!({});
        assert!(plan.merge(&reply.to_string()).is_err());
    }

    #[test]
    fn evidence_drift_and_unverified_quotes_never_supply_cached_support() {
        let (mut m, d) = fixture();
        let step = point_step();
        let old = packet(&m, &d).unwrap();
        let mut checks = supported(&old);
        m.revision.push('b');
        let changed = packet(&m, &d).unwrap();
        assert!(project(&step, &changed, changed.clone(), &checks).is_none());
        checks["arguments"]["quote"] = json!("没有出现过的引文");
        checks["dispatch"]["status"] = json!("conflict");
        let Plan::Partial { request, .. } = project(&step, &old, old.clone(), &checks).unwrap()
        else {
            panic!()
        };
        assert!(request["points"].get("result").is_none());
        assert_eq!(request["points"].as_object().unwrap().len(), 2);
        checks["result"]["status"] = json!("uncertain");
        assert!(project(&step, &old, old.clone(), &checks).is_none());
    }

    #[test]
    fn blind_read_depends_on_actual_page_and_complete_observations() {
        let (m, mut d) = fixture();
        let mut result = json!({"prediction":"第一个会变","reason":"改变传入的值","questions":[],
            "paths":["entry>dispatch>direct>result","entry>dispatch>invoke>result"],
            "reading":"两条路径都能返回",
            "transfer":{"judgment":"unknown","case":"两次都直接返回","reasoning":"没有记录具体路径","observation":"查看回调调用记录","quote":d.explanation}});
        let cache = |draft: &Draft, r: &Value| reader::cache(&m, draft, &r.to_string());
        let saved = cache(&d, &result).unwrap();
        d.recap.push_str("仅改小结。");
        assert_eq!(cache(&d, &result), Some(saved.clone()));
        d.introduction.push_str("开场变了。");
        assert_ne!(cache(&d, &result), Some(saved));
        result["questions"] = json!([{"question":"为什么？"}]);
        assert!(cache(&d, &result).is_none());
        result["questions"] = json!([]);
        result["paths"] = json!(["entry>dispatch>direct>result"]);
        assert!(cache(&d, &result).is_none());
    }
}
