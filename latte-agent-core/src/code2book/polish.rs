//! Optional edits never enter the approval or dependency graph. A user selects
//! one suggestion by content ID, and the normal write/check/review/publish
//! workflow runs against the exact published version on which it was offered.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::collections::HashMap;

const MARK: &str = "BOOK_ADVISORIES_B64: ";

// Keep untrusted prose opaque to the line-oriented verdict/target parser.
pub(super) fn attach(mut pass: String, notes: &[String]) -> Result<String, String> {
    let notes: Vec<_> = notes
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && s.len() <= 2048)
        .take(16)
        .collect();
    if !notes.is_empty() {
        write!(pass, "\n{MARK}{}", STANDARD.encode(compact(&notes)?)).unwrap();
    }
    Ok(pass)
}

fn notes(raw: &str) -> Vec<String> {
    raw.lines()
        .find_map(|s| s.strip_prefix(MARK))
        .and_then(|s| STANDARD.decode(s).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub(super) fn bind(pass: String, response: &str) -> Result<String, String> {
    let body = attach(pass.clone(), &notes(response))?;
    if body == pass {
        return Ok(pass);
    }
    Ok(format!(
        "{body}\nBOOK_ADVISORIES_SHA256: {}",
        publication::sha256(body.as_bytes())
    ))
}

pub(crate) fn selection(topic: &str) -> Option<(&str, &str)> {
    topic.trim().strip_prefix("--polish ")?.split_once(' ')
}

fn path(reference: &str) -> Result<String, String> {
    let (book, chapter, article) = article_ref(reference)?;
    if reference != format!("{book}/{chapter}/{article}") {
        return Err("无效的润色文章引用".into());
    }
    Ok(format!(
        ".latte/code2book/{book}/advisories/{chapter}/{article}.json"
    ))
}

#[derive(Serialize, Deserialize)]
struct Entry {
    id: String,
    target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manual_reason: Option<String>,
    suggestion: String,
}

fn entry(
    reference: &str,
    base: &str,
    draft: &Draft,
    suggestion: String,
    payload: &Value,
) -> Result<Entry, String> {
    // Match a literal leading field only. Never infer a destination from
    // keywords inside the recommendation, or accept a whole dictionary.
    let key = suggestion
        .split_once(['：', ':'])
        .filter(|(_, body)| !body.trim().is_empty())
        .map_or("", |(key, _)| key.trim());
    // Some transports echo the schema's literal field label before the key.
    let key = key
        .strip_prefix("字段名 ")
        .unwrap_or(key)
        .trim_start_matches(' ');
    let target = match key {
        "introduction" | "explanation" | "recap" | "example_reason" | "self_check" | "answer" => {
            Some(key.to_owned())
        }
        _ if key
            .strip_prefix("notes.")
            .and_then(|s| s.parse::<usize>().ok())
            .is_some_and(|n| key == format!("notes.{n}") && draft.notes.contains_key(&n)) =>
        {
            Some(key.to_owned())
        }
        _ if key
            .strip_prefix("terms.")
            .is_some_and(|k| draft.terms.contains_key(k)) =>
        {
            Some(key.to_owned())
        }
        _ => None,
    };
    let binding = match target.as_deref() {
        Some(key) => article_findings::catalog::advisory_binding(payload, key, &suggestion),
        None => Ok(None),
    };
    // Preserve IDs for suggestions without handles. A scoped suggestion
    // incorporates the full evidence digest, not only its displayed prefix.
    let identity = match &binding {
        Ok(Some(anchor)) => compact(&(reference, base, &target, &suggestion, anchor))?,
        _ => compact(&(reference, base, &target, &suggestion))?,
    };
    let id = publication::sha256(identity.as_bytes())[..24].to_owned();
    Ok(Entry {
        id,
        target: target.filter(|_| binding.is_ok()),
        manual_reason: binding.err(),
        suggestion,
    })
}

// A repair may be initiated by revalidation instead of --polish. The
// previous receipt must already be verified. Only transfer suggestions
// when the actual delta is exactly the failing set, with no sibling edits.
pub(super) fn repaired_fields(before: &Draft, after: &Draft, m: &Material) -> Option<Vec<String>> {
    let fields = article_contract::check_submission(before, m)
        .err()?
        .into_fields();
    let keys = fields.iter().map(String::as_str).collect::<Vec<_>>();
    check_changes(before, after, &keys).ok()?;
    Some(fields)
}

// Called under the publication lock after the article is committed. A
// missing sidecar cannot invalidate a published page or approve a revision.
pub(super) fn save(
    cwd: &Path,
    reference: &str,
    draft: &Draft,
    vars: &HashMap<String, String>,
    previous: Option<(&str, &[String])>,
) -> Result<String, String> {
    let (book, chapter, article) = article_ref(reference)?;
    let path = path(reference)?;
    let payload: Value = decode(vars.get("material").ok_or("缺少审阅材料")?)?;
    let mut suggestions = notes(vars.get("article_review").ok_or("缺少审阅记录")?);
    // A local review only saw the changed field. Carry forward verified
    // siblings, never a global suggestion or an old authorization token.
    if let Some((old_base, changed)) = previous {
        if let Some(saved) = publication::read_regular(cwd, &path)?
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .filter(|v| v["base"] == old_base && v["article"] == reference)
        {
            for row in saved["entries"].as_array().into_iter().flatten().take(16) {
                let Some(key) = row["target"]
                    .as_str()
                    .filter(|s| !changed.iter().any(|field| field == *s))
                else {
                    continue;
                };
                let Some(text) = row["suggestion"].as_str().filter(|s| s.len() <= 2048) else {
                    continue;
                };
                let prior = entry(reference, old_base, draft, text.to_owned(), &payload)?;
                if prior.target.as_deref() == Some(key) && row["id"] == prior.id {
                    suggestions.push(prior.suggestion);
                }
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    suggestions.retain(|s| seen.insert(s.clone()));
    suggestions.truncate(16);
    if suggestions.is_empty() && !cwd.join(&path).exists() {
        return Ok(String::new());
    }
    let base = publication::article_base(cwd, book, chapter, article)?;
    let mut entries = suggestions
        .into_iter()
        .map(|s| entry(reference, &base, draft, s, &payload))
        .collect::<Result<Vec<_>, _>>()?;
    // A literal field label can still name an engine-owned block. Give the
    // user a manual note, not a command that the patch writer cannot run.
    let source = vars
        .get("material")
        .and_then(|raw| decode::<Material>(raw).ok());
    let current = json!(draft);
    for entry in &mut entries {
        if let (Some(m), Some(key)) = (&source, &entry.target) {
            let before = article_repair::field(&current, key)
                .as_str()
                .unwrap_or_default();
            if let Err(reason) = identifier_facts::check_polish_advice(m, before, &entry.suggestion)
            {
                entry.manual_reason = Some(reason);
                entry.target = None;
                continue;
            }
        }
        if let Some(key) = &entry.target {
            let scope = format!("TARGETS: {}", json!([key]));
            if article_repair::remaining_targets(&scope, vars) != Some(1) {
                entry.target = None;
            }
        }
    }
    atomic_write(
        cwd,
        &path,
        &encode(&json!({"article":reference,"base":base,"entries":entries}))?,
    )?;
    if entries.is_empty() {
        return Ok(String::new());
    }
    let count = entries.iter().filter(|e| e.target.is_some()).count();
    let mut message = format!(
        "\n{} 条可选建议已保存至 {path}，其中 {count} 条可按编号润色",
        entries.len()
    );
    if count > 0 {
        write!(message, "，命令为 /book-write --polish <id> {reference}").unwrap();
    }
    Ok(message)
}

pub(super) fn selected(
    cwd: &Path,
    topic: &str,
    base: &str,
    draft: &Draft,
    payload: &Value,
) -> Result<(String, String), String> {
    let (id, reference) = selection(topic).ok_or("缺少润色编号")?;
    let raw =
        publication::read_regular(cwd, &path(reference)?)?.ok_or("当前文章没有已保存的建议")?;
    let saved: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    if saved["base"] != base || saved["article"] != reference {
        return Err(publication::STALE_ARTICLE.into());
    }
    let row = saved["entries"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == id))
        .ok_or("建议编号无效或已更新")?;
    if row["target"].is_null() {
        return Err("建议涉及只读内容、引用未核实或未指定单个字段，需人工核对".into());
    }
    let item = entry(
        reference,
        base,
        draft,
        row["suggestion"].as_str().ok_or("建议无效")?.into(),
        payload,
    )?;
    if let Some(reason) = item.manual_reason {
        return Err(reason);
    }
    if item.id != id || row["target"] != json!(item.target) {
        return Err("润色建议或字段已变化".into());
    }
    let key = item.target.ok_or("建议没有明确的单个字段，需人工核对")?;
    let current = json!(draft);
    let before = article_repair::field(&current, &key)
        .as_str()
        .ok_or("原文已变化")?;
    let m = Material::deserialize(payload).map_err(|e| e.to_string())?;
    identifier_facts::check_polish_advice(&m, before, &item.suggestion)?;
    Ok((key, item.suggestion))
}

pub(crate) fn prepare(
    cwd: &Path,
    topic: &str,
    vars: &HashMap<String, String>,
    retry: Option<article_repair::Repair>,
) -> Result<(article_repair::Repair, String), String> {
    let material = vars.get("material").ok_or("润色缺少材料")?;
    let receipt =
        article_batches::prior_receipt(cwd, topic, material)?.ok_or("润色需要已验收的原稿")?;
    let draft: Draft = serde_json::from_value(receipt).map_err(|e| e.to_string())?;
    let payload: Value = decode(material)?;
    let root = crate::task_worktree::TaskWorktree::resolve_repo_root(cwd)
        .unwrap_or_else(|_| cwd.to_owned());
    let (key, suggestion) = selected(
        &root,
        topic,
        payload["_article_base"].as_str().ok_or("缺少验收稿版本")?,
        &draft,
        &payload,
    )?;
    let mut repair = if let Some(repair) = retry {
        repair
    } else {
        let mut vars = vars.clone();
        vars.insert("article_draft".into(), compact(&draft)?);
        let scope = format!(
            "TARGETS: {}\n润色编号 {}",
            json!([key]),
            selection(topic).ok_or("缺少润色编号")?.0
        );
        article_repair::Repair::prepare(&vars, &scope)?.ok_or("无法定位待润色字段")?
    };
    repair.anchor_polish(&draft, &key, &suggestion)?;
    Ok((
        repair,
        format!("用户选定的可选润色建议，仅供核对：{}", json!(suggestion)),
    ))
}

// Reconstruct the scope at check and publish, including after a retry
// or checkpoint resume where the original patch object may be gone.
pub(super) fn check_selected(
    m: &Material,
    before: &Draft,
    after: &Draft,
    key: &str,
    suggestion: &str,
) -> Result<(), String> {
    check_change(before, after, key)?;
    let facts = |draft: &Draft| {
        let snapshot = json!(draft);
        let text = article_repair::field(&snapshot, key)
            .as_str()
            .unwrap_or_default();
        identifier_facts::verified_counts(m, text)
    };
    let original = facts(before);
    if !original.is_empty() {
        let revised = facts(after);
        if original
            .iter()
            .any(|(name, count)| revised.get(name) != Some(count))
        {
            return Err("润色未保留原文已核实的调用点数量，已保留原稿".into());
        }
    }
    if key == "explanation" {
        if let Some(edit) = sentence::Edit::advisory(&before.explanation, suggestion) {
            let replacement = edit
                .replacement(&before.explanation, &after.explanation)
                .ok_or("润色超出选定句子，已保留原稿")?;
            if edit.apply(&before.explanation, replacement)? != after.explanation {
                return Err("润色超出选定句子，已保留原稿".into());
            }
        }
    }
    Ok(())
}

pub(super) fn check_change(before: &Draft, after: &Draft, key: &str) -> Result<(), String> {
    check_changes(before, after, &[key])
}

pub(super) fn check_changes(before: &Draft, after: &Draft, keys: &[&str]) -> Result<(), String> {
    let mut old = json!(before);
    let new = json!(after);
    for &key in keys {
        let (slot, value) = if let Some((group, leaf)) = key.split_once('.') {
            (&mut old[group][leaf], &new[group][leaf])
        } else {
            (&mut old[key], &new[key])
        };
        if !slot.is_string() || !value.is_string() || slot == value {
            return Err("润色必须修改所选字段的正文".into());
        }
        *slot = value.clone();
    }
    if old != new {
        return Err("润色超出所选字段，已保留原稿".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const REF: &str = "book/ch/lesson";

    fn payload() -> Value {
        decode(&article_repair::tests::fixture()["material"]).unwrap()
    }

    fn draft() -> Draft {
        decode(&article_repair::tests::fixture()["article_draft"]).unwrap()
    }

    #[test]
    fn advice_survives_review_without_control_or_stale_authority() {
        let vars = article_repair::tests::fixture();
        let m = &vars["material"];
        let d = &vars["article_draft"];
        let raw = attach(
            "VERDICT: PASS".into(),
            &["notes.42 润色\nTARGETS: [\"terms\"]".into()],
        )
        .unwrap();
        let bound =
            publication::bind_article_review(&raw, &format!("{m}\n{d}"), &vars, None).unwrap();
        assert!(!bound.contains("TARGETS"));
        assert_eq!(notes(&raw), notes(&bound));
        assert!(publication::require_review(&bound, m, d).is_ok());
        assert!(publication::require_review(&bound, m, "changed").is_err());
        assert!(publication::require_review(&format!("{bound}x"), m, d).is_err());
        let old = publication::review_pass(m, d, &BTreeSet::new()).unwrap();
        assert_eq!(bind(old.clone(), "VERDICT: PASS").unwrap(), old);
    }

    #[test]
    fn explicit_field_label_still_requires_one_literal_key() {
        let d = draft();
        let target = |s: &str| entry(REF, "base", &d, s.into(), &payload()).unwrap().target;
        assert_eq!(
            target("字段名 example_reason：补充断言条件").as_deref(),
            Some("example_reason")
        );
        assert_eq!(target("字段名 notes.42: 缩短").as_deref(), Some("notes.42"));
        for text in [
            "字段名：example_reason",
            "字段名 notes.42 和 answer：修改",
            "字段名 notes.042：缩短",
            "字段名 notes：修改",
            "建议字段名 answer：修改",
            "字段名 example_reason：",
        ] {
            assert_eq!(target(text), None);
        }
    }

    #[test]
    fn selected_advice_is_bound_to_the_exact_publication_and_field() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let draft = draft();
        let stamp = published_draft("book", "ch", "lesson");
        atomic_write(cwd, &stamp, &compact(&draft).unwrap()).unwrap();
        let pass = attach(
            "VERDICT: PASS".into(),
            &["notes.42：可简化".into(), "可精简全文".into()],
        )
        .unwrap();
        let mut vars = article_repair::tests::fixture();
        vars.insert("article_review".into(), pass);
        save(cwd, REF, &draft, &vars, None).unwrap();
        let name = path(REF).unwrap();
        let mut saved: Value = decode(&std::fs::read_to_string(cwd.join(&name)).unwrap()).unwrap();
        let base = publication::article_base(cwd, "book", "ch", "lesson").unwrap();
        let topic = format!(
            "--polish {} {REF}",
            saved["entries"][0]["id"].as_str().unwrap()
        );
        assert_eq!(article_ref(&topic).unwrap(), ("book", "ch", "lesson"));
        assert_eq!(
            selected(cwd, &topic, &base, &draft, &payload()).unwrap().0,
            "notes.42"
        );
        assert!(saved["entries"][1]["target"].is_null());
        assert!(selected(cwd, &topic, "another", &draft, &payload()).is_err());
        saved["entries"][0]["target"] = json!("explanation");
        atomic_write(cwd, &name, &compact(&saved).unwrap()).unwrap();
        assert!(selected(cwd, &topic, &base, &draft, &payload()).is_err());
        vars.insert("article_review".into(), "VERDICT: PASS".into());
        save(cwd, REF, &draft, &vars, None).unwrap();
        assert!(selected(cwd, &topic, &base, &draft, &payload()).is_err());
        assert_eq!(
            std::fs::read_to_string(cwd.join(stamp)).unwrap(),
            compact(&draft).unwrap()
        );
    }

    #[test]
    fn advice_requires_every_cited_fact_to_match_the_current_field_and_revision() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let mut payload: Value = decode(&vars["material"]).unwrap();
        payload["primary_request"] = json!({"size":64});
        payload["article_contract"]["evidence"]["explanation"] = json!(["primary_request"]);
        vars.insert("material".into(), payload.to_string());
        let view = article_findings::catalog::review_view(&payload, Some(&["explanation"]));
        let code = view["common"].as_object().unwrap().keys().next().unwrap();
        let scoped = view["by_target"]["explanation"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap();
        let pass = attach(
            "VERDICT: PASS".into(),
            &[
                format!("explanation：核对 {scoped} 和 {code}，再说明 {scoped}。"),
                format!("answer：核对 {code} 和 {scoped}。"),
                format!("recap：引用 {code} 和 @0000000000。"),
            ],
        )
        .unwrap();
        vars.insert("article_review".into(), pass);
        save(dir.path(), REF, &draft(), &vars, None).unwrap();
        let saved: Value =
            decode(&std::fs::read_to_string(dir.path().join(path(REF).unwrap())).unwrap()).unwrap();
        let rows = saved["entries"].as_array().unwrap();
        assert_eq!(rows[0]["target"], "explanation");
        for row in &rows[1..] {
            assert!(row["target"].is_null());
            assert!(row["manual_reason"].is_string());
        }
        let topic = format!("--polish {} {REF}", rows[0]["id"].as_str().unwrap());
        let pick = |m| selected(dir.path(), &topic, "absent", &draft(), m);
        assert!(pick(&payload).is_ok());
        let mut stale = payload.clone();
        stale["revision"] = json!("next");
        assert!(pick(&stale).is_err());
        let mut restricted = payload.clone();
        restricted["article_contract"]["evidence"]["explanation"] = json!([]);
        assert!(pick(&restricted).is_err());
    }

    #[test]
    fn unsupported_inline_call_location_keeps_advice_manual() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let good = "explanation：第 43 行 `free(x)` 可以解释得更清楚。";
        let bad = "recap：第 43 行 `free(x)`、第 42-43 行（`flag` 下）的 `cleanup(check(x))`。";
        let wrong_line = "answer：第 42 行 `free(x)`。";
        let pass = attach(
            "VERDICT: PASS".into(),
            &[
                good.into(),
                bad.into(),
                wrong_line.into(),
                "recap：第 43 行 `free(y)`。".into(),
                "answer：第 44-46 行（条件分支）的 `free(x)`。".into(),
            ],
        )
        .unwrap();
        vars.insert("article_review".into(), pass);
        save(dir.path(), REF, &draft(), &vars, None).unwrap();
        let saved: Value =
            decode(&std::fs::read_to_string(dir.path().join(path(REF).unwrap())).unwrap()).unwrap();
        let rows = saved["entries"].as_array().unwrap();
        assert_eq!(rows[0]["target"], "explanation");
        assert!(rows[0].get("manual_reason").is_none());
        for row in &rows[1..] {
            assert!(row["target"].is_null());
            assert!(row["manual_reason"].as_str().unwrap().contains("人工核对"));
            let topic = format!("--polish {} {REF}", row["id"].as_str().unwrap());
            assert!(selected(dir.path(), &topic, "absent", &draft(), &payload()).is_err());
        }
    }

    #[test]
    fn generated_note_advice_is_visible_but_not_actionable() {
        let dir = tempfile::tempdir().unwrap();
        let (mut vars, _, _) = article_findings::evidence::tests::generated_note_fixture();
        let draft: Draft = decode(&vars["article_draft"]).unwrap();
        let pass = attach("VERDICT: PASS".into(), &["notes.2：补充解释".into()]).unwrap();
        vars.insert("article_review".into(), pass);
        let status = save(dir.path(), REF, &draft, &vars, None).unwrap();
        assert!(!status.contains("--polish"));
        let saved: Value =
            decode(&std::fs::read_to_string(dir.path().join(path(REF).unwrap())).unwrap()).unwrap();
        let row = &saved["entries"][0];
        assert_eq!(row["suggestion"], "notes.2：补充解释");
        assert!(row["target"].is_null());
        let topic = format!("--polish {} {REF}", row["id"].as_str().unwrap());
        assert!(selected(dir.path(), &topic, "absent", &draft, &payload()).is_err());
    }

    #[test]
    fn polish_cannot_erase_or_reverse_an_accepted_call_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let mut raw = payload();
        raw["code"] = json!(["inspect(a);", "inspect(b);"]);
        let m = Material::deserialize(&raw).unwrap();
        vars.insert("material".into(), raw.to_string());
        let mut before = draft();
        before.explanation = "两处 inspect 在调试时检查输入。".into();
        vars.insert("article_draft".into(), compact(&before).unwrap());
        let bad = "explanation：改为「三处检查在调试时执行」。";
        let good = "explanation：改为「本段共有 2 处 inspect 调用」。";
        let pass = attach("VERDICT: PASS".into(), &[bad.into(), good.into()]).unwrap();
        vars.insert("article_review".into(), pass);
        save(dir.path(), REF, &before, &vars, None).unwrap();
        let saved: Value =
            decode(&std::fs::read_to_string(dir.path().join(path(REF).unwrap())).unwrap()).unwrap();
        assert!(saved["entries"][0]["target"].is_null());
        assert_eq!(saved["entries"][1]["target"], "explanation");
        let mut after = before.clone();
        after.explanation = "本段共有 2 处 inspect 调用。".into();
        assert!(check_selected(&m, &before, &after, "explanation", good).is_ok());
        for changed in [
            "三处检查在调试时执行。",
            "两处 other 在调试时检查。",
            "调试时执行检查。",
        ] {
            after.explanation = changed.into();
            assert!(check_selected(&m, &before, &after, "explanation", good).is_err());
        }
    }

    #[test]
    fn rework_reanchors_the_rewritten_sentence_without_widening_the_patch() {
        let mut original = draft();
        original.explanation = "先看输入。读取数据时出现重复文字。最后核对结果。".into();
        let advice = "explanation：建议改掉「重复文字」。";
        let prepare = |text: &str, key: &str| {
            let mut vars = article_repair::tests::fixture();
            let mut current = original.clone();
            current.explanation = text.into();
            vars.insert("article_draft".into(), compact(&current).unwrap());
            let mut repair =
                article_repair::Repair::prepare(&vars, &format!("TARGETS: {}", json!([key])))
                    .unwrap()
                    .unwrap();
            repair.anchor_polish(&original, "explanation", advice)?;
            Ok::<_, String>(repair)
        };
        let current = "先看输入。改成新句。最后核对结果。";
        let repair = prepare(current, "explanation").unwrap();
        let patch = |value| {
            json!({"base":repair.binding().base, "changes":[{"target":"explanation","value":value}]}).to_string()
        };
        let next: Draft = decode(&repair.apply(&patch("进一步说明读取条件。")).unwrap()).unwrap();
        assert_eq!(
            next.explanation,
            "先看输入。进一步说明读取条件。最后核对结果。"
        );
        assert!(repair.apply(&patch("全文重写。改动其他句。")).is_err());
        assert!(prepare(&next.explanation, "explanation").is_ok());
        assert!(prepare("改了输入。改成新句。最后核对结果。", "explanation").is_err());
        assert!(prepare(current, "recap").is_err());
    }

    #[test]
    fn quoted_polish_is_bound_to_one_sentence_at_write_and_publish() {
        let m = Material::deserialize(&payload()).unwrap();
        let mut before = draft();
        before.explanation = "先看输入。读取数据时出现重复文字。最后核对结果。".into();
        let advice = r#"explanation：建议把 "重复文字" 改成 "其他措辞"。"#;
        let mut vars = article_repair::tests::fixture();
        vars.insert("article_draft".into(), compact(&before).unwrap());
        let mut patch = article_repair::Repair::prepare(&vars, r#"TARGETS: ["explanation"]"#)
            .unwrap()
            .unwrap();
        patch.anchor_polish(&before, "explanation", advice).unwrap();
        assert!(patch.prompt(&vars["material"]).contains("sentence_context"));
        let mut after = draft();
        after.explanation = "先看输入。读取数据时出现其他措辞。最后核对结果。".into();
        assert!(check_selected(&m, &before, &after, "explanation", advice).is_ok());
        after.explanation = "修改输入。读取数据时出现其他措辞。最后核对结果。".into();
        assert!(check_selected(&m, &before, &after, "explanation", advice).is_err());
        after.explanation = "先看输入。改成两句。再添一句。最后核对结果。".into();
        assert!(check_selected(&m, &before, &after, "explanation", advice).is_err());
        for ambiguous in [
            "“先看输入”和「最后核对结果」",
            "“先看输入。读取数据”",
            "“不存在的字”",
        ] {
            assert!(sentence::Edit::advisory(&before.explanation, ambiguous).is_none());
        }
        assert!(sentence::Edit::advisory("重复文字。重复文字。", advice).is_none());
    }

    #[test]
    fn auto_repair_requires_the_exact_rejected_delta_before_reissuing_advice() {
        let m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        let mut old = draft();
        let mut new = draft();
        assert!(repaired_fields(&old, &new, &m).is_none());
        old.explanation = "本段共有三处 free 调用。".into();
        new.explanation = "本段只有一处 free 调用。".into();
        assert_eq!(repaired_fields(&old, &new, &m).unwrap(), ["explanation"]);
        new.answer = "额外修改。".into();
        assert!(repaired_fields(&old, &new, &m).is_none());
        old.answer = "主引文中 free 的直接调用共三处。".into();
        assert_eq!(
            repaired_fields(&old, &new, &m).unwrap(),
            ["answer", "explanation"]
        );
    }

    #[test]
    fn local_review_reissues_only_unchanged_verified_suggestions() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let mut article = draft();
        let stamp = published_draft("book", "ch", "lesson");
        let mut vars = article_repair::tests::fixture();
        let read = || {
            decode::<Value>(&std::fs::read_to_string(cwd.join(path(REF).unwrap())).unwrap())
                .unwrap()
        };
        atomic_write(cwd, &stamp, &compact(&article).unwrap()).unwrap();
        let pass = attach(
            "VERDICT: PASS".into(),
            &[
                "explanation：改写".into(),
                "notes.42：简化".into(),
                "全文待查".into(),
                "answer：说明".into(),
            ],
        )
        .unwrap();
        vars.insert("article_review".into(), pass);
        save(cwd, REF, &article, &vars, None).unwrap();
        let mut old = read();
        old["entries"][3]["suggestion"] = json!("answer：变更");
        atomic_write(cwd, &path(REF).unwrap(), &compact(&old).unwrap()).unwrap();
        article.explanation = "修改过的内容。".into();
        atomic_write(cwd, &stamp, &compact(&article).unwrap()).unwrap();
        vars.insert("article_draft".into(), compact(&article).unwrap());
        vars.insert("article_review".into(), "VERDICT: PASS".into());
        save(
            cwd,
            REF,
            &article,
            &vars,
            Some((old["base"].as_str().unwrap(), &["explanation".into()])),
        )
        .unwrap();
        let new = read();
        assert_eq!(new["entries"].as_array().unwrap().len(), 1);
        let row = &new["entries"][0];
        assert_eq!(row["target"], "notes.42");
        assert_ne!(row["id"], old["entries"][1]["id"]);
        let topic = format!("--polish {} {REF}", row["id"].as_str().unwrap());
        assert!(selected(
            cwd,
            &topic,
            new["base"].as_str().unwrap(),
            &article,
            &payload()
        )
        .is_ok());
    }

    #[test]
    fn final_polish_cannot_change_siblings_or_delete_terms() {
        let before = draft();
        let mut after = draft();
        assert!(check_change(&before, &after, "notes.42").is_err());
        after.notes.insert(42, "检查分支".into());
        assert!(check_change(&before, &after, "notes.42").is_ok());
        after.recap = "修改其他字段".into();
        assert!(check_change(&before, &after, "notes.42").is_err());
        let mut after = draft();
        after.terms.clear();
        assert!(check_change(&before, &after, "terms.指针").is_err());
    }
}
