//! An editor can keep a multi-lesson assignment even after publishing a
//! target changes the model's routing evidence. A new source invalidates it.
use super::*;
pub(in crate::code2book) mod assessment;
pub(in crate::code2book) mod breakdown;
pub(in crate::code2book) mod facts;

#[derive(Serialize, Deserialize)]
struct Plan {
    scope: String,
    targets: Vec<String>,
    answers: BTreeMap<String, Answer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    breakdown: Option<breakdown::Breakdown>,
}
#[derive(Serialize, Deserialize)]
struct Answer {
    version: String,
    quote: String,
}

fn path(reference: &str, index: usize) -> String {
    let (book, rest) = reference.split_once('/').unwrap();
    format!(".latte/code2book/{book}/reader-plans/{rest}/{index}.json")
}
fn digest(data: &impl Serialize) -> Result<String, String> {
    Ok(publication::sha256(compact(data)?.as_bytes()))
}
fn scope(view: &Value, origin: usize, index: usize, keys: &[String]) -> Result<String, String> {
    let rows = view["articles"].as_array().unwrap();
    let a = &rows[origin];
    let read = &a["teaching"]["blind_read"];
    let mut goals = Vec::new();
    for k in keys {
        let Some(t) = rows[origin + 1..].iter().find(|t| t["key"] == *k) else {
            return Ok(String::new());
        };
        goals.push((&t["reference"], &t["title"], &t["question"]));
    }
    digest(&(&view["revision"], &a["reference"], read, index, goals))
}
fn state<'a>(view: &'a Value, k: &str) -> &'a str {
    view["memory"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["key"] == k))
        .and_then(|m| m["state"].as_str())
        .unwrap_or("invalid")
}

fn evidence(cwd: &Path, t: &Value) -> Result<(String, Value), String> {
    let (id, ch, k) = article_ref(t["reference"].as_str().ok_or("无篇目路径")?)?;
    let file = board_context::open(cwd, &published_draft(id, ch, k))?.ok_or("缺少验收稿")?;
    use std::io::Read;
    let mut raw = Vec::new();
    file.take(2 * 1024 * 1024)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    let data: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    Ok((publication::sha256(&raw), data))
}

fn grounded(data: &Value, q: &str) -> bool {
    (6..=480).contains(&q.chars().count())
        && q.chars().filter(|c| c.is_alphanumeric()).count() >= 4
        && ["explanation", "recap", "example_reason"]
            .iter()
            .any(|k| data[*k].as_str().is_some_and(|s| s.contains(q)))
}

fn handoff(origin: &Value, question: &Value, task: &Value) -> Value {
    let mut value = json!({"from":origin,"question":question,"scope":task["goal"]});
    if let Some(checks) = task.get("checks").filter(|_| task["source_blocked"] != true) {
        value["checks"] = checks.clone();
    }
    value
}

pub(in crate::code2book) fn attach(cwd: &Path, view: &mut Value) -> Result<(), String> {
    let mut plans = vec![];
    let Some(rows) = view["articles"].as_array() else {
        return Ok(());
    };
    for (i, a) in rows.iter().enumerate() {
        if state(view, a["key"].as_str().unwrap()) == "invalid" {
            continue;
        }
        let Some(qs) = a["teaching"]["blind_read"]["questions"].as_array() else {
            continue;
        };
        for (index, q) in qs.iter().enumerate() {
            let file = path(a["reference"].as_str().unwrap(), index);
            let Some(plan) = board_context::read::<Plan>(cwd, &file)? else {
                continue;
            };
            if plan.scope.is_empty()
                || plan.targets.is_empty()
                || plan.scope != scope(view, i, index, &plan.targets)?
            {
                continue;
            }
            let mut tasks = vec![];
            let mut active = plan.breakdown.as_ref();
            if let Some(b) = active {
                let input = breakdown::packet(view, &plan.targets, &q["question"])?;
                if b.source != digest(&input)?
                    || input["checks"]
                        .as_object()
                        .unwrap()
                        .iter()
                        .any(|(id, point)| {
                            b.tasks
                                .get(point["target"].as_str().unwrap())
                                .and_then(|items| items.get(id))
                                .and_then(|item| item.basis.as_deref())
                                != point["test"].as_str()
                        })
                {
                    active = None
                }
            }
            let stale = plan.breakdown.is_some() && active.is_none();
            for k in &plan.targets {
                let Some(t) = rows.iter().find(|t| t["key"] == *k) else {
                    continue;
                };
                let mut task = json!({"key":k,"goal":t["question"],"status":"planned"});
                if let Some(b) = active {
                    task["checks"] = json!(b.tasks.get(k));
                    task["can_revise"] = json!(!plan.answers.contains_key(k));
                    if let Some(record) = b.audits.get(k) {
                        facts::project(cwd, view, t, &mut task, record);
                    } else {
                        facts::preflight(cwd, view, t, &mut task);
                    }
                }
                match state(view, k) {
                    "invalid" => task["status"] = json!("invalid"),
                    "confirmed" | "explained" => {
                        let (version, data) = evidence(cwd, t)?;
                        let item = handoff(&a["key"], &q["question"], &task);
                        task["supplied"] = json!(
                            data["_blocks"]["teaching"]["reader_handoff"]
                                .as_array()
                                .is_some_and(|items| items.contains(&item))
                        );
                        task["version"] = json!(version);
                        task["status"] = json!("pending");
                        if let Some(ans) = plan.answers.get(k) {
                            if !stale && ans.version == version && grounded(&data, &ans.quote) {
                                task["status"] = json!("verified");
                                task["quote"] = json!(ans.quote);
                            } else {
                                task["status"] = json!("reopened")
                            }
                        }
                    }
                    _ => {}
                }
                tasks.push(task);
            }
            let verified = tasks.iter().filter(|t| t["status"] == "verified").count();
            plans.push(json!({"origin":a["key"],"index":index,"question":q["question"],"targets":tasks,
              "designer":active.map(|b|&b.model),"stale_checks":stale,"can_split":plan.answers.is_empty()||stale,
              "verified":verified,"complete":verified==plan.targets.len(),"snapshot":digest(&plan)?}));
        }
    }
    view["reader_plans"] = json!(plans);
    Ok(())
}

pub(in crate::code2book) fn update(
    cwd: &Path,
    id: &str,
    ch: &str,
    key: &str,
    action: EditorialAction,
) -> Result<Value, String> {
    use EditorialAction::*;
    let _guard = publication::lock(cwd, id)?;
    let view = board_context::board_book_context(cwd, &format!("docs/books/{id}/OUTLINE.md"))?;
    let reference = format!("{id}/{ch}/{key}");
    let rows = view["articles"].as_array().unwrap();
    let i = rows
        .iter()
        .position(|a| a["reference"] == reference)
        .ok_or("篇目不存在")?;
    let (index, token) = match &action {
        AssignQuestion { question, snapshot }
        | ReviewAnswer {
            question, snapshot, ..
        }
        | CancelQuestion { question, snapshot } => (*question, snapshot),
        _ => return Err("无效承接操作".into()),
    };
    let file = path(&reference, index);
    let current = view["reader_plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["origin"] == key && p["index"] == index);
    let plan = if matches!(action, AssignQuestion { .. }) {
        let route = &rows[i]["teaching"]["routing"];
        let item = &route["rows"][index];
        if current.is_some()
            || route["snapshot"] != *token
            || item["action"] != "later"
            || state(&view, key) == "invalid"
        {
            return Err("分流建议已变化或已加入计划，请刷新".into());
        }
        let targets: Vec<String> =
            serde_json::from_value(item["targets"].clone()).map_err(|e| e.to_string())?;
        Plan {
            scope: scope(&view, i, index, &targets)?,
            targets,
            answers: BTreeMap::new(),
            breakdown: None,
        }
    } else {
        let current = current
            .filter(|p| p["snapshot"] == *token)
            .ok_or("承接计划已变化，请刷新")?;
        let mut plan: Plan = board_context::read(cwd, &file)?.ok_or("承接计划不存在")?;
        if current["stale_checks"] == true && matches!(action, ReviewAnswer { .. }) {
            return Err("请先根据新目录重新细化问题".into());
        }
        if let ReviewAnswer {
            target,
            version,
            quote,
            ..
        } = action
        {
            let task = current["targets"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["key"] == target && t["version"] == version)
                .ok_or("请核对最新有效验收稿")?;
            if quote.trim().is_empty() {
                if task["status"] != "verified" {
                    return Err("请提供正文引文".into());
                }
                plan.answers.remove(&target);
            } else {
                let t = rows.iter().find(|a| a["key"] == target).unwrap();
                let (latest, data) = evidence(cwd, t)?;
                if latest != version || !grounded(&data, quote.trim()) {
                    return Err("请提供当前讲解、示例推演或小结中的连续原文（6 至 480 字）".into());
                }
                plan.answers.insert(
                    target,
                    Answer {
                        version,
                        quote: quote.trim().into(),
                    },
                );
            }
        } else {
            plan.targets.clear();
            plan.answers.clear();
        }
        plan
    };
    atomic_write(cwd, &file, &encode(&plan)?)?;
    Ok(json!({"saved":true}))
}

pub(in crate::code2book) fn inject(
    cwd: &Path,
    id: &str,
    key: &str,
    payload: &mut Value,
) -> Result<(), String> {
    let dir=cwd.join(format!(".latte/code2book/{id}"));
    if !dir.join("reader-plans").is_dir() && !dir.join("reader-readiness").is_dir()
    {
        return Ok(());
    }
    let (mut view, _) = board_context::projection(cwd, &format!("docs/books/{id}/OUTLINE.md"))?;
    attach(cwd, &mut view)?;
    readiness::inject(cwd,&view,key,payload);
    let incoming = handoffs(&view, key)?;
    if !incoming.is_empty() {
        payload["teaching_plan"]["reader_handoff"] = json!(incoming);
    }
    Ok(())
}

fn handoffs(view: &Value, key: &str) -> Result<Vec<Value>, String> {
    let mut incoming = vec![];
    for p in view["reader_plans"].as_array().unwrap() {
        if let Some(task) = p["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == key)
        {
            incoming.push(handoff(&p["origin"], &p["question"], task));
        }
    }
    if compact(&incoming)?.len() > 8192 {
        return Err("承接问题过多，请先整理本篇的盲读承接计划".into());
    }
    Ok(incoming)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_current_grounded_answers_count_and_other_targets_survive() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let mut view = json!({"revision":"r1","articles":[
            {"key":"a","reference":"book/ch/a","teaching":{"blind_read":{"questions":[{"question":"何时回退？"}]}}},
            {"key":"b","reference":"book/ch/b","question":"初始化条件？"},
            {"key":"c","reference":"book/ch/c","question":"缓存状态？"}],
            "memory":[{"key":"a","state":"explained"},{"key":"b","state":"explained"},{"key":"c","state":"planned"}]});
        let targets = vec!["b".to_string(), "c".to_string()];
        let mut plan = Plan {
            scope: scope(&view, 0, 0, &targets).unwrap(),
            targets,
            answers: BTreeMap::new(),
            breakdown: None,
        };
        let file = path("book/ch/a", 0);
        let text = "缓存耗尽会转交备用函数。";
        for (k, q) in [("b", "初始化失败会转交备用函数。"), ("c", text)] {
            let raw = encode(&json!({"explanation":q})).unwrap();
            atomic_write(cwd, &published_draft("book", "ch", k), &raw).unwrap();
            plan.answers.insert(
                k.into(),
                Answer {
                    version: publication::sha256(raw.as_bytes()),
                    quote: q.into(),
                },
            );
        }
        atomic_write(cwd, &file, &encode(&plan).unwrap()).unwrap();
        attach(cwd, &mut view).unwrap();
        assert_eq!(view["reader_plans"][0]["verified"], 1);
        assert_eq!(view["reader_plans"][0]["complete"], false);
        view["memory"][2]["state"] = json!("explained");
        attach(cwd, &mut view).unwrap();
        assert_eq!(view["reader_plans"][0]["complete"], true);
        atomic_write(
            cwd,
            &published_draft("book", "ch", "c"),
            &encode(&json!({"explanation":text,"updated":true})).unwrap(),
        )
        .unwrap();
        attach(cwd, &mut view).unwrap();
        assert_eq!(view["reader_plans"][0]["verified"], 1);
        assert_eq!(view["reader_plans"][0]["targets"][1]["status"], "reopened");
        view["memory"][1]["state"] = json!("invalid");
        attach(cwd, &mut view).unwrap();
        assert_eq!(view["reader_plans"][0]["verified"], 0);
        view["articles"][0]["teaching"]["blind_read"]["questions"][0]["question"] =
            json!("改成另一题？");
        attach(cwd, &mut view).unwrap();
        assert_eq!(view["reader_plans"], json!([]));
    }
}
