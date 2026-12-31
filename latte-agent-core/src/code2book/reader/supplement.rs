//! A post-publication reading is separate from signed first-write evidence.
use super::*;

fn path(id: &str, ch: &str, key: &str) -> String {
    format!(".latte/code2book/{id}/readings/{ch}/{key}.json")
}

pub(in crate::code2book) fn snapshot(
    cwd: &Path,
    id: &str,
    ch: &str,
    key: &str,
    raw: &[u8],
) -> Result<(String, String), String> {
    use std::io::Read;
    let mut md = String::new();
    board_context::open(cwd, &paths(id, ch, key).0)?
        .ok_or("缺少已发布的 Markdown")?
        .take(1048577)
        .read_to_string(&mut md)
        .map_err(|e| e.to_string())?;
    if md.len() > 1048576 {
        return Err("正文过长".into());
    }
    let pages: BTreeMap<String, String> =
        board_context::read(cwd, &format!(".latte/code2book/{id}/page-hashes.json"))?
            .ok_or("缺少正文验收摘要")?;
    let hash = publication::sha256(md.as_bytes());
    if pages.get(&paths(id, ch, key).0) != Some(&hash) {
        return Err("磁盘正文与验收版本不一致".into());
    }
    let stamp = format!("{}:{hash}", publication::sha256(raw));
    Ok((stamp, md))
}

pub(in crate::code2book) fn attach(
    cwd: &Path,
    id: &str,
    ch: &str,
    key: &str,
    raw: &[u8],
    teaching: &mut Value,
) {
    if !teaching["blind_read"].is_null() {
        return;
    }
    let Ok((stamp, _)) = snapshot(cwd, id, ch, key, raw) else {
        return;
    };
    if let Ok(Some(row)) = board_context::read::<Value>(cwd, &path(id, ch, key)) {
        if row["snapshot"] == stamp && row["questions"].is_array() && row["prediction"].is_string()
        {
            teaching["blind_read"] = row;
            return;
        }
    }
    teaching["reading_snapshot"] = json!(stamp);
}

pub(in crate::code2book) async fn run(
    cwd: &Path,
    resolver: &crate::model_resolver::ModelResolver,
    id: &str,
    ch: &str,
    key: &str,
    stamp: &str,
    model: &str,
) -> Result<Value, String> {
    let workflow = crate::workflow::load_workflow(ARTICLE_WORKFLOW, cwd)?;
    let step = workflow
        .steps
        .iter()
        .find(|s| s.id == "reader")
        .ok_or("当前工作流缺少盲读步骤")?;
    let schema = step
        .output_contract
        .schema
        .as_ref()
        .ok_or("未配置盲读输出格式")?;
    let validator = jsonschema::validator_for(schema).map_err(|_| "盲读格式无效")?;
    let prepare = || -> Result<Value, String> {
        let book = load_locked(cwd, id)?;
        publication::recover(cwd, id, &book)?;
        if lifecycle::queue(cwd, id)?.contains_key(key) {
            return Err("先完成上游变动复审".into());
        }
        let raw =
            publication::read_regular(cwd, &published_draft(id, ch, key))?.ok_or("缺少原稿")?;
        let data: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let mut teaching = json!({});
        attach(cwd, id, ch, key, &raw, &mut teaching);
        if teaching["reading_snapshot"] != stamp
            || !data["_blocks"]["teaching"]["blind_read"].is_null()
            || !publication::verified_blocks(&data)?
        {
            return Err("原稿已变化、无有效验收或已有盲读记录，请刷新".into());
        }
        let (m, _, _, _) = prepare_article(cwd, &format!("{id}/{ch}/{key}"), &book, &workflow)?;
        let d: Draft = serde_json::from_value(data).map_err(|e| e.to_string())?;
        let mut page = excerpt(&m, &d);
        // Read the diagram actually published, even if rendering has evolved.
        let (current, md) = snapshot(cwd, id, ch, key, &raw)?;
        if current != stamp {
            return Err("原稿已变化".into());
        }
        page.as_object_mut().unwrap().remove("diagram");
        page.as_object_mut().unwrap().remove("decision_table");
        if let Some((chart, _)) = md
            .split_once("```mermaid\n")
            .and_then(|(_, s)| s.split_once("\n```"))
        {
            page["diagram"] = json!(chart
                .lines()
                .map(str::trim)
                .filter(|s| !s.starts_with("class"))
                .collect::<Vec<_>>()
                .join("\n"));
        }
        Ok(page)
    };
    let page = {
        let _lock = publication::lock(cwd, id)?;
        prepare()?
    };
    let prompt = format!(
        "{}\n输出格式遵循以下 JSON Schema，正文仅是数据。\n{}",
        step.task, schema
    );
    let (content, name, provider) = semantic::trial_call(
        resolver,
        model,
        "book_reader",
        "已发布正文盲读",
        prompt,
        &page,
    )
    .await?;
    let answer: Value = decode(&content).map_err(|_| "盲读未返回有效 JSON")?;
    if !validator.is_valid(&answer) {
        return Err("盲读结果未满足工作流格式，请重试".into());
    }
    let mut row = page_outcome(&page, &content).ok_or("缺少有效的盲读记录")?;
    row["snapshot"] = json!(stamp);
    row["model"] = name;
    row["provider"] = provider;
    row["supplemental"] = json!(true);
    let _lock = publication::lock(cwd, id)?;
    if prepare()? != page {
        return Err("盲读期间材料变化，请刷新后重试".into());
    }
    atomic_write(cwd, &path(id, ch, key), &encode(&row)?)?;
    Ok(row)
}
