//! A lesson has one reader outcome. Examples and source-specific checks
//! support that outcome. Scheduling alone never authorizes a prior claim.
use super::*;
mod scope;
pub(super) use scope::analyze as writing_scope;

fn target(a: &Article) -> &str {
    a.reader
        .as_ref()
        .map(|r| r.goal.as_str())
        .unwrap_or(&a.question)
}

pub(super) fn plan(a: &Article) -> Value {
    let mut needs = BTreeSet::new();
    needs.extend(a.after.iter());
    needs.extend(a.writing_dependencies());
    if let Some(reader) = &a.reader {
        if reader.from != "base" {
            needs.insert(&reader.from);
        }
    }
    let prerequisites = needs
        .into_iter()
        .map(|key| {
            json!({
                "article":key,"point":format!("{key}#claim"),
                "reading":a.after.contains(key)||a.reader.as_ref().is_some_and(|r|r.from==*key),
                "writing":a.writing_dependencies().contains(key)
            })
        })
        .collect::<Vec<_>>();
    let mut checks = vec![json!({"id":format!("{}#claim",a.key),"field":"recap","test":target(a)})];
    if let Some(c) = &a.coverage {
        checks.push(
            json!({"id":format!("{}#example",a.key),"field":"example_result",
            "test":format!("在「{}」条件下，核对「{}」",c.condition,c.observe)}),
        );
        if let Some(other) = &c.contrast {
            checks.push(
                json!({"id":format!("{}#contrast",a.key),"field":"explanation",
                "test":format!("对照「{}」，解释「{}」",other.condition,other.observe)}),
            );
        }
    }
    let mut plan = json!({"question":a.question,"source":a.source,"prerequisites":prerequisites,"points":checks});
    if let Some(scope) = writing_scope(a) {
        plan["points"][0]["test"] = scope["main"].clone();
        plan["scope"] = scope;
    }
    // Plan the reader's question before the example. Do not copy the
    // expected result or the secondary case into the opening.
    let main = a.topic.as_ref().map(|t| t.question.as_str())
        .or_else(|| plan.pointer("/scope/main").and_then(Value::as_str))
        .unwrap_or_else(|| a.question.strip_prefix("本篇问答：").unwrap_or(&a.question));
    let mut opening = json!({"question":main,"resolve_in":["explanation","recap"]});
    if let Some(c) = &a.coverage {
        opening["scene"] = json!(c.condition);
    }
    plan["opening"] = opening;
    plan
}

// Store the derived projection with the outline in the same atomic write.
// Always derive it again on read, including for books created before this field.
pub(super) fn snapshot(book: &Book) -> Result<String, String> {
    let mut data = json!(book);
    data["teaching_plan"] = json!(
        outline_articles(&book.outline)
            .map(|a| (&a.key, plan(a)))
            .collect::<BTreeMap<_, _>>()
    );
    encode(&data)
}

pub(super) fn handoff(a: &Article, payload: &mut Value) {
    let mut lesson = plan(a);
    if let Some(question) = lesson.pointer("/scope/question").cloned() {
        lesson["question"] = question;
    }
    // Keep preceding lesson material out of local example and body passes.
    lesson.as_object_mut().unwrap().remove("prerequisites");
    lesson["guide"] = json!(
        "先从 opening 的场景提一个读者能观察的问题。主例只演示这一问，讲解给出依据，小结直答。不要把目录里的函数清单或预期结果写进开场。计划不是源码证据，未验证的前提不要当成结论，编号不写进正文。"
    );
    payload["teaching_plan"] = lesson;
    if let Some(upstream) = payload["article_contract"]["upstream"].as_object_mut() {
        let ids = upstream
            .get("recaps")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(key, _)| (key.clone(), format!("{key}#claim")))
            .collect::<BTreeMap<_, _>>();
        if !ids.is_empty() {
            upstream.insert("point_ids".into(), json!(ids));
        }
    }
}

// Bind each supplied prerequisite and the exact passage accepted for each
// target. A matching hash proves which text was reviewed, not comprehension.
pub(super) fn record(payload: &Value, draft: &Draft, blocks: &mut Value) {
    let Some(plan) = payload.get("teaching_plan") else {
        return;
    };
    let text = json!(draft);
    let mut points = plan["points"].as_array().cloned().unwrap_or_default();
    if let Some(extra) = payload["point_plan"].as_object() {
        let key = payload["article_contract"]["article"]
            .as_str()
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("");
        for (name, item) in extra {
            points.push(
                json!({"id":format!("{key}#{name}"),"field":item["field"],"test":item["test"],
                "check":blocks["point_checks"][name]["status"]}),
            );
        }
    }
    for p in &mut points {
        if let Some(value) = p["field"].as_str().and_then(|field| text[field].as_str()) {
            p["content_sha256"] = json!(publication::sha256(value.as_bytes()));
        }
    }
    let upstream = &payload["article_contract"]["upstream"];
    let mut supplied = BTreeMap::new();
    for (key, recap) in upstream["recaps"].as_object().into_iter().flatten() {
        if let Some(value) = recap.as_str() {
            supplied.insert(
                key,
                json!({"point":format!("{key}#claim"),
                "content_sha256":publication::sha256(value.as_bytes())}),
            );
        }
    }
    blocks["teaching"] = json!({"points":points,"supplied":supplied});
    if let Some(inventory) = plan.get("source_inventory") {
        blocks["teaching"]["inventory_mentions"] = source_inventory::mentions(inventory, &text);
        blocks["teaching"]["inventory_hash"] =
            json!(publication::sha256(inventory.to_string().as_bytes()));
    }
    if let Some(items) = plan.get("reader_terms") {
        blocks["teaching"]["reader_terms"] = items.clone();
    }
    if let Some(incoming) = plan.get("reader_handoff") {
        blocks["teaching"]["reader_handoff"] = incoming.clone();
    }
}

pub(super) fn reader_question(row: &Value) -> &Value {
    // Splitting the writer's checks alone must not change the reader input
    // or invalidate a prior assessment just by removing the legacy prefix.
    let original = row["question"].as_str().unwrap_or_default();
    row.pointer("/teaching/scope/question")
        .filter(|q| q.is_string() && original.strip_prefix("本篇问答：") != q.as_str())
        .unwrap_or(&row["question"])
}

pub(super) fn view(a: &Article, receipt: Option<&Value>) -> Value {
    let mut result = plan(a);
    if let Some(data) = receipt {
        let record = &data["_blocks"]["teaching"];
        if let Some(points) = record["points"].as_array() {
            let mut rows = points.clone();
            for p in &mut rows {
                if let Some(text) = p["field"].as_str().and_then(|f| data[f].as_str()) {
                    if p["content_sha256"] == publication::sha256(text.as_bytes()) {
                        p["excerpt"] = json!(text.chars().take(180).collect::<String>());
                    }
                }
            }
            result["points"] = json!(rows);
            result["supplied"] = record["supplied"].clone();
            result["blind_read"] = record["blind_read"].clone();
            if let Some(items) = record.get("reader_terms") {
                result["reader_terms"] = items.clone();
            }
        }
    }
    result
}

pub(super) fn ids(key: &str, field: &str, extra: &Value, book: &Book) -> Vec<String> {
    let Some(a) = outline_articles(&book.outline).find(|a| a.key == key) else {
        return vec![];
    };
    let mut ids = Vec::new();
    for point in plan(a)["points"].as_array().into_iter().flatten() {
        if point["field"] == field {
            if let Some(id) = point["id"].as_str() {
                ids.push(id.to_owned());
            }
        }
    }
    for (name, item) in extra.as_object().into_iter().flatten() {
        if item["field"] == field {
            ids.push(format!("{key}#{name}"));
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    fn article() -> Article {
        serde_json::from_value(
            json!({"key":"branch","title":"何时返回","question":"何时返回？",
        "source":{"path":"x.c","symbol":"run","start":1,"end":2},
        "reader":{"from":"intro","goal":"判断是否提前返回"},
        "after":["intro"],"write_after":["cache"],
        "coverage":{"condition":"缓存命中","observe":"直接返回","stages":["entry"],
        "contrast":{"condition":"未命中","observe":"使用备用路径"}}}),
        )
        .unwrap()
    }
    #[test]
    fn distinguish_reader_sequence_from_the_supplied_writing_context() {
        let a = article();
        let data = plan(&a);
        assert_eq!(data["opening"],json!({"question":"何时返回？","scene":"缓存命中","resolve_in":["explanation","recap"]}));
        assert_eq!(data["points"].as_array().unwrap().len(), 3);
        assert_eq!(data["points"][0]["test"], "判断是否提前返回");
        assert_eq!(data["prerequisites"][0]["point"], "cache#claim");
        assert_eq!(data["prerequisites"][0]["reading"], false);
        assert_eq!(data["prerequisites"][1]["writing"], false);
        let mut payload = json!({"article_contract":{"article":"demo/ch/branch","upstream":{
            "recaps":{"cache":"缓存按大小分类。"},"omitted":["intro"]}}});
        handoff(&a, &mut payload);
        let local = article_batches::local_material(&payload);
        assert!(local["teaching_plan"]["prerequisites"].is_null());
        assert!(!local.to_string().contains("缓存按大小分类"));
        assert_eq!(
            payload["article_contract"]["upstream"]["point_ids"],
            json!({"cache":"cache#claim"})
        );
    }

    #[test]
    fn only_display_evidence_for_matching_accepted_text() {
        let mut receipt = json!({"recap":"命中时返回","_blocks":{"teaching":{"points":[
            {"id":"branch#claim","field":"recap","content_sha256":publication::sha256("命中时返回".as_bytes())}]}}});
        assert_eq!(
            view(&article(), Some(&receipt))["points"][0]["excerpt"],
            "命中时返回"
        );
        receipt["recap"] = json!("总是返回");
        assert!(view(&article(), Some(&receipt))["points"][0]["excerpt"].is_null());
        assert!(view(&article(), None)["points"][0]["excerpt"].is_null());
    }
}
