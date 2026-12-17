//! Transport for fresh outlines only. Resolve order locally and keep the
//! original record indexes stable until the whole batch passes validation.
use super::*;

pub(crate) fn decoder(survey: &str) -> Option<crate::workflow::submission::RecordDecoder> {
    let survey: Survey = decode(survey).ok()?;
    Some(std::sync::Arc::new(move |records| {
        assemble(records, survey.route.as_ref())
    }))
}

fn assemble(records: &[Value], route: Option<&planning::Route>) -> Result<Value, String> {
    let mut book = json!({});
    let mut parts = vec![];
    let mut count = 0;
    let mut finished = false;
    for (i, row) in records.iter().enumerate() {
        let issue = |reason: &str| {
            format!("/records/{i} {reason}。仅替换此位置的完整记录对象，保留其余记录。")
        };
        let mut item = row.clone();
        let kind = item.as_object_mut().and_then(|o| o.remove("record"));
        let kind = kind
            .as_ref()
            .and_then(Value::as_str)
            .ok_or_else(|| issue("需要一行完整的 JSON 对象及 record 类型"))?;
        let text = |field: &str| item[field].as_str().is_some_and(|s| !s.trim().is_empty());
        match kind {
            "book"
                if i == 0
                    && text("title")
                    && text("promise")
                    && item.as_object().unwrap().len() == 2 =>
            {
                book = item;
            }
            "part"
                if i > 0
                    && text("title")
                    && text("goal")
                    && item.as_object().unwrap().len() == 2 =>
            {
                item["chapters"] = json!([]);
                parts.push(item);
            }
            "chapter"
                if text("key")
                    && text("title")
                    && text("goal")
                    && item.as_object().unwrap().len() == 3 =>
            {
                let part = parts.last_mut().ok_or_else(|| issue("章之前缺少编"))?;
                item["articles"] = json!([]);
                part["chapters"].as_array_mut().unwrap().push(item);
            }
            "article" => {
                let chapter = parts
                    .last_mut()
                    .and_then(|p| p["chapters"].as_array_mut()?.last_mut())
                    .ok_or_else(|| issue("文章之前缺少章"))?;
                if let Some(route) = route {
                    route.expand_draft_experiment(&mut item);
                }
                serde_path_to_error::deserialize::<_, Article>(&item)
                    .map_err(|e| issue(&format!("文章字段错误 {e}")))?;
                chapter["articles"].as_array_mut().unwrap().push(item);
                count += 1;
            }
            "end" if i + 1 == records.len() && item.as_object().unwrap().is_empty() => {
                finished = true
            }
            _ => {
                return Err(issue(
                    "类型、字段或顺序错误，依次为 book、part、chapter、article、end",
                ));
            }
        }
    }
    if !finished
        || !(2..=24).contains(&count)
        || parts.iter().any(|p| {
            let chapters = p["chapters"].as_array().unwrap();
            chapters.is_empty()
                || chapters
                    .iter()
                    .any(|c| c["articles"].as_array().unwrap().is_empty())
        })
    {
        return Err("记录不完整。每编须含章，每章须含文章，全书 2–24 篇，末行为 {\"record\":\"end\"}。请补齐后提交完整记录。".into());
    }
    book["parts"] = Value::Array(parts);
    Ok(book)
}
