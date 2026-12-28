//! An objection is not evidence that the quoted text is still present.
//! Restrict this check to a verified patch chain on the same material.
use super::*;

pub(in crate::code2book) fn quotes(reason: &str) -> impl Iterator<Item = &str> {
    static QUOTES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"「([^」]+)」|“([^”]+)”|"([^"]+)"|`([^`]+)`"#).unwrap()
    });
    QUOTES.captures_iter(reason).filter_map(|c| {
        (1..=4)
            .find_map(|i| c.get(i))
            .map(|m| m.as_str().trim())
            .filter(|s| !s.is_empty())
    })
}

fn matches_text(text: &str, quote: &str) -> bool {
    text.trim() == quote || (quote.chars().count() >= 8 && text.contains(quote))
}

// A comparison of old and new prose can legitimately quote both. Only
// flag a quotation that disappeared without any current-field anchor.
pub(in crate::code2book) fn stale_targets(
    before: &Value,
    current: &Value,
    receipt: &str,
) -> BTreeSet<String> {
    parse(receipt)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            let old = article_repair::field(before, &item.target).as_str()?;
            let now = article_repair::field(current, &item.target).as_str()?;
            (old != now
                && quotes(&item.reason).any(|s| matches_text(old, s) && !now.contains(s))
                && !quotes(&item.reason).any(|s| matches_text(now, s)))
            .then_some(item.target)
        })
        .collect()
}

// A structured finding has a designated evidence column. The draft quote,
// impact and suggested replacement cannot supply additional evidence.
fn anchor(reason: &str) -> Option<&str> {
    let tail = if let Some(gap) = reason.strip_prefix("[GAP]") {
        gap
    } else {
        let fact = reason.strip_prefix("[FACT]")?.trim_start();
        fact.strip_prefix("词条名")
            .unwrap_or(fact)
            .strip_prefix('「')?
            .split_once('」')?
            .1
    };
    tail.trim_start()
        .strip_prefix('「')?
        .split_once('」')
        .map(|(s, _)| s)
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize)]
enum Proof {
    Line(String, u64),
    Handle(String),
}

// Compare individual locations, not the digest of an ordered bundle.
// A multiline span and catalog IDs for those rows prove the same thing.
fn proofs(m: &Value, target: &str, citation: &str) -> Option<BTreeSet<Proof>> {
    if citation.starts_with(source_span::PREFIX) {
        let (path, start, end) = source_span::verified_range(m, target, citation)?;
        return Some(
            (start..=end)
                .map(|line| Proof::Line(path.clone(), line))
                .collect(),
        );
    }
    if !citation.starts_with(catalog::PREFIX) {
        let (path, line) = if let Some((line, _)) = evidence::numbered_row(citation, m) {
            (m["source_path"].as_str()?, line)
        } else {
            source_span::unique_fragment(m, target, citation)?
        };
        return Some(BTreeSet::from([Proof::Line(path.into(), line)]));
    }
    catalog_proofs(m, target, citation, false)
}

// Expand verified supporting excerpts only for novelty comparisons. A whole
// excerpt must never authorize a line-specific repair or change a ledger key.
fn catalog_proofs(
    m: &Value,
    target: &str,
    citation: &str,
    expand_supporting: bool,
) -> Option<BTreeSet<Proof>> {
    catalog::verified_ids(m, target, citation)?;
    let (refs, _) = citation.strip_prefix(catalog::PREFIX)?.split_once(' ')?;
    let mut result = BTreeSet::new();
    for item in refs.split(',') {
        let (id, label) = item.split_once('=')?;
        if let Some(line) = label.strip_prefix("code:L") {
            result.insert(Proof::Line(m["source_path"].as_str()?.into(), line.parse().ok()?));
            continue;
        }
        if expand_supporting {
            let span = label.strip_prefix("supporting_evidence[")
                .and_then(|s| s.strip_suffix(']'))
                .and_then(|i| i.parse::<usize>().ok())
                .and_then(|i| m["supporting_evidence"].get(i))
                .and_then(source_span::supporting_range);
            if let Some((path, lines)) = span {
                result.extend(lines.map(|n| Proof::Line(path.into(), n)));
                continue;
            }
        }
        result.insert(Proof::Handle(id.into()));
    }
    Some(result)
}

#[derive(Clone)]
pub(super) struct LineReference {
    path: String,
    number: String,
    unambiguous: bool,
}

impl LineReference {
    pub(super) fn present(&self, value: &Value) -> bool {
        let Some(text) = value.as_str() else {
            return false;
        };
        // Counts such as "共 42 行" and identifier suffixes are not references.
        static BARE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?:第\s*([0-9]+)\s*行|(?:^|[^A-Za-z0-9_:/])L([0-9]+)(?-u:\b))").unwrap()
        });
        if self.unambiguous && BARE.captures_iter(text).any(|hit| {
            hit.get(1).or_else(|| hit.get(2)).is_some_and(|n| n.as_str() == self.number)
        }) {
            return true;
        }
        let qualified = format!("{}:{}", self.path, self.number);
        let token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '-' | '.');
        text.match_indices(&qualified).any(|(start, _)| {
            !text[..start].ends_with(token)
                && !text[start + qualified.len()..]
                    .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        })
    }
}

#[derive(Clone)]
pub(super) enum Requirement {
    Line(LineReference),
    Literal(literal::Literal),
}

impl Requirement {
    pub(super) fn present(&self, value: &Value) -> bool {
        match self {
            Self::Line(line) => line.present(value),
            Self::Literal(site) => site.present(value),
        }
    }

    pub(super) fn message(&self) -> &'static str {
        match self {
            Self::Line(_) => "缺失审阅指出的源码行号，请在本字段引用对应行，跨文件重号时请写路径:行号",
            Self::Literal(literal::Literal::Condition(_)) => "请引用指定的完整 if 条件，保留运算符和实参顺序",
            Self::Literal(literal::Literal::Argument(_)) => "请在被指出的字段引用指定的完整实参标记",
            Self::Literal(literal::Literal::Call(_)) => "缺失指定调用，请在本字段引用完整调用并保留实参顺序",
            Self::Literal(literal::Literal::Return(_)) => "缺失指定返回语句，请在本字段引用完整的 return 表达式",
        }
    }
}

pub(super) fn bound_literal(m: &Value, target: &str, citation: &str, kind: &str) -> Option<literal::Literal> {
    if !citation.starts_with(catalog::PREFIX) && !citation.starts_with(source_span::PREFIX) {
        return None;
    }
    let locations = proofs(m, target, citation)?;
    if kind == literal::ARGUMENT {
        if locations.len() != 1 {
            return None;
        }
        let (entry, _) = citation.strip_prefix(catalog::PREFIX)?.split_once(' ')?;
        let (_, marker) = entry.split_once("=argument_refs:")?;
        return Some(literal::Literal::Argument(marker.to_owned()));
    }
    let Proof::Line(path, start) = locations.first()? else { return None };
    if path != m["source_path"].as_str()? {
        return None;
    }
    let (end, site) = literal::ranges(m).remove(&(*start, kind))?;
    // A supporting excerpt may have the same coordinates. Require the
    // exact primary rows, including indentation, for a raw span receipt.
    if citation.starts_with(source_span::PREFIX) {
        let offset = usize::try_from(start.checked_sub(m["start_line"].as_u64()?)?).ok()?;
        let rows = m["code"].as_array()?.get(offset..offset.checked_add(locations.len())?)?;
        let raw = rows.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?.join("\n");
        if source_span::bind(m, target, &raw)? != citation {
            return None;
        }
    }
    let exact = locations.iter().map(|proof| match proof {
        Proof::Line(file, n) if file == path => Some(*n),
        _ => None,
    }).eq((*start..=end).map(Some));
    exact.then_some(site)
}

pub(super) fn requirement(m: &Value, item: &Finding) -> Result<Option<Requirement>, ()> {
    if let Some((citation, detail)) = item.reason.strip_prefix("[GAP]「")
        .and_then(|s| s.split_once("」影响：")) {
        if let Some(kind) = literal::tag(detail) {
            let site = bound_literal(m, &item.target, citation, kind).ok_or(())?;
            return Ok(Some(Requirement::Literal(site)));
        }
    }
    Ok(required_line(m, item)?.map(Requirement::Line))
}

// Only an explicit omission in the impact can require a citation. Evidence
// used to explain a condition does not itself oblige the writer to cite it.
pub(super) fn required_line(m: &Value, item: &Finding) -> Result<Option<LineReference>, ()> {
    let Some((citation, detail)) = item
        .reason
        .strip_prefix("[GAP]「")
        .and_then(|tail| tail.split_once("」影响："))
    else {
        return Ok(None);
    };
    let Some(number) = detail
        .split_once("。建议：")
        .and_then(|(impact, _)| review::omitted_line(impact))
    else {
        return Ok(None);
    };
    if !(citation.starts_with(catalog::PREFIX) || citation.starts_with(source_span::PREFIX)) {
        return Ok(None);
    }
    let locations = proofs(m, &item.target, citation).ok_or(())?;
    let Proof::Line(path, line) = select_line(locations, number).ok_or(())? else {
        return Err(());
    };
    Ok(Some(LineReference {
        unambiguous: source_span::unique_path_at(m, &item.target, &path, line),
        path,
        number: line.to_string(),
    }))
}

fn select_line(locations: BTreeSet<Proof>, number: &str) -> Option<Proof> {
    let line = number.parse::<u64>().ok()?;
    let mut matching = locations
        .into_iter()
        .filter(|proof| matches!(proof, Proof::Line(_, n) if *n == line));
    let first = matching.next()?;
    matching.next().is_none().then_some(first)
}

// Only a standalone location request has a single deterministic obligation.
// Preserve the full evidence and wording for compound objections.
fn standalone_line(impact: &str) -> Option<&str> {
    if impact.contains(['，', ',', '。', '；', ';']) {
        return None;
    }
    review::omitted_line(impact)
}

// A compound impact may include a missing line and a separate explanation.
pub(super) fn satisfied_key(m: &Value, draft: &Value, item: &Finding) -> Option<String> {
    let (_, detail) = item.reason.strip_prefix("[GAP]「")?.split_once("」影响：")?;
    let (impact, _) = detail.split_once("。建议：")?;
    if literal::tag(impact).is_none() && standalone_line(impact).is_none() {
        return None;
    }
    let obligation = requirement(m, item).ok()??;
    if !obligation.present(article_repair::field(draft, &item.target)) {
        return None;
    }
    finding_key(m, draft, item)
}

fn review_proofs(m: &Value, target: &str, reason: &str) -> Option<BTreeSet<Proof>> {
    let citation = anchor(reason)?;
    if reason.starts_with("[GAP]「")
        && (citation.starts_with(catalog::PREFIX) || citation.starts_with(source_span::PREFIX))
    {
        if let Some(number) = reason
            .split_once("」影响：")
            .and_then(|(_, detail)| detail.split_once("。建议："))
            .and_then(|(impact, _)| standalone_line(impact))
        {
            let locations = proofs(m, target, citation)?;
            return Some(BTreeSet::from([select_line(locations, number)?]));
        }
    }
    if citation.starts_with(catalog::PREFIX) {
        catalog_proofs(m, target, citation, true)
    } else {
        proofs(m, target, citation)
    }
}

// A GAP has no rejected quotation. The impact identifies the omission;
// the suggested wording does not. Do not equate different omissions just
// because they refer to the same source line.
pub(super) fn finding_key(m: &Value, draft: &Value, item: &Finding) -> Option<String> {
    if let Some(tail) = item.reason.strip_prefix("[GAP]「") {
        let (citation, detail) = tail.split_once("」影响：")?;
        let (impact, suggestion) = detail.split_once("。建议：")?;
        if impact.trim().is_empty()
            || suggestion.trim().is_empty()
            || !(citation.starts_with(catalog::PREFIX) || citation.starts_with(source_span::PREFIX))
        {
            return None;
        }
        let locations = proofs(m, &item.target, citation)?;
        // For literal requirements the pinned expression defines the entire
        // obligation. Rephrasing the impact cannot create a new correction.
        if let Some(kind) = literal::tag(impact) {
            let site = bound_literal(m, &item.target, citation, kind)?;
            return Some(json!(["literal-v1", m["revision"], item.target, kind, site.text(), locations]).to_string());
        }
        if let Some(number) = standalone_line(impact) {
            let line = select_line(locations, number)?;
            return Some(json!(["line-v1", m["revision"], item.target, line]).to_string());
        }
        let impact = impact.split_whitespace().collect::<Vec<_>>().join(" ");
        return Some(json!(["gap-v1", m["revision"], item.target, impact, locations]).to_string());
    }
    let (quote, tail) = item.reason.strip_prefix("[FACT]「")?.split_once("」「")?;
    let (citation, _) = tail.split_once("」影响：")?;
    if quote.chars().count() < 8
        || article_repair::field(draft, &item.target).as_str()?.matches(quote).count() != 1
        || !(citation.starts_with(catalog::PREFIX) || citation.starts_with(source_span::PREFIX))
    {
        return None;
    }
    let locations = proofs(m, &item.target, citation)?;
    Some(json!(["fact-v1", m["revision"], item.target, quote, locations]).to_string())
}

fn new_evidence(ledger: &ledger::Ledger, m: &Value, current: &Value, item: &Finding) -> bool {
    if anchor(&item.reason).is_some() {
        // Never reinterpret an ambiguous fragment or stale binding as free
        // text. Only legacy findings without an evidence column fall through.
        let Some(mut new) = review_proofs(m, &item.target, &item.reason) else {
            return false;
        };
        if !evidence::supported(item, m, current) {
            return false;
        }
        for old in ledger.reasons(&item.target) {
            if let Some(prior) = review_proofs(m, &item.target, old) {
                new.retain(|key| !prior.contains(key));
                if new.is_empty() {
                    return false;
                }
            }
        }
        return !new.is_empty();
    }
    let value = article_repair::field(current, &item.target);
    let columns = item
        .reason
        .split_once("影响：")
        .map_or(item.reason.as_str(), |(text, _)| text);
    // A FACT's first quote is the disputed prose. It cannot independently
    // reopen the field when the source column is invalid or already known.
    let fact = item.reason.starts_with("[FACT]");
    if fact && !evidence::supported(item, m, current) {
        return false;
    }
    quotes(columns).enumerate().any(|(index, s)| {
        if fact && index != 1 {
            return false;
        }
        if ledger.cited(&item.target, s) {
            return false;
        }
        value.as_str().is_some_and(|text| matches_text(text, s))
            || value.as_object().is_some_and(|rows| {
                rows.values()
                    .filter_map(Value::as_str)
                    .any(|v| matches_text(v, s))
            })
            || (s.chars().count() >= 8
                && std::iter::once(&m["code"])
                    .chain(
                        m["supporting_evidence"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|e| &e["code"]),
                    )
                    .filter_map(Value::as_array)
                    .flatten()
                    .filter_map(Value::as_str)
                    .any(|line| line.contains(s)))
    })
}

pub(in crate::code2book) fn unsupported_reopens(
    ledger: &ledger::Ledger,
    m: &Value,
    current: &Value,
    receipt: &str,
    disputed: &BTreeMap<String, usize>,
) -> BTreeSet<String> {
    let Some(items) = parse(receipt) else {
        return disputed.keys().cloned().collect();
    };
    let mut missing = BTreeSet::new();
    for item in items {
        if !disputed.contains_key(&item.target) {
            continue;
        }
        if !new_evidence(ledger, m, current, &item) {
            missing.insert(item.target);
        }
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;
    use article_repair::ReviewBaseline;

    fn reject(field: &str, reason: &str) -> String {
        normalize(&format!("VERDICT: REJECT\nFIX: {field} | {reason}")).unwrap()
    }

    #[test]
    fn reopens_compare_supporting_rows_across_handles_spans_and_raw_quotes() {
        let vars = article_repair::tests::fixture();
        let mut m: Value = decode(&vars["material"]).unwrap();
        let draft: Value = decode(&vars["article_draft"]).unwrap();
        m["supporting_evidence"] = json!([{
            "source":{"path":"other.c","start":42,"end":44,"symbol":"worker"},
            "code":["if (x) return;", "release_resource(x);", "finish_operation(x);"]
        }]);
        let view = catalog::view(&m);
        let id = view
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, label)| **label == "supporting_evidence[0]")
            .unwrap()
            .0;
        let handle = catalog::bind(&m, "answer", id).unwrap();
        let span = |code: &str| source_span::bind(&m, "answer", code).unwrap();
        let partial = span("if (x) return;\nrelease_resource(x);");
        let all = span("if (x) return;\nrelease_resource(x);\nfinish_operation(x);");
        let gap = |citation: &str| {
            reject(
                "answer",
                &format!("[GAP]「{citation}」影响：遗漏处理过程。建议：补充说明。"),
            )
        };
        let disputed = BTreeMap::from([("answer".to_string(), 1)]);
        let blocked = |history: &[&str], citation: &str| {
            let mut ledger = ledger::Ledger::default();
            for old in history {
                ledger.reject_with_material(&m, &draft, &gap(old));
            }
            unsupported_reopens(&ledger, &m, &draft, &gap(citation), &disputed).contains("answer")
        };
        assert!(blocked(&[&partial], "release_resource"));
        assert!(blocked(&["release_resource"], "release_resource(x);"));
        assert!(blocked(&[&handle], &partial));
        assert!(blocked(&[&all], &handle));
        assert!(blocked(&[&partial, "finish_operation(x);"], &handle));
        assert!(!blocked(&[&partial], &handle));
        assert!(!blocked(&[&partial], "finish_operation(x);"));
        assert!(blocked(&[], "if (x) return;"));
        assert!(!blocked(&[&handle], "a.c:42:if (x) return;"));
        assert!(blocked(&[&handle], "if (x) return;"));
    }

    #[test]
    fn reopens_compare_verified_rows_across_bundles_spans_and_replay() {
        let vars = article_repair::tests::fixture();
        let m: Value = decode(&vars["material"]).unwrap();
        let draft: Value = decode(&vars["article_draft"]).unwrap();
        let view = catalog::view(&m);
        let id = |label: &str| {
            view.as_object()
                .unwrap()
                .iter()
                .find(|(_, value)| *value == label)
                .unwrap()
                .0
                .clone()
        };
        let a = id("code:L42");
        let b = id("code:L43");
        let bind = |ids: &str| catalog::bind(&m, "answer", ids).unwrap();
        let span = source_span::bind(&m, "answer", "if (x) return;\nfree(x);").unwrap();
        let gap = |citation: &str| {
            reject(
                "answer",
                &format!("[GAP]「{citation}」影响：建议补充「根据当前分支判断是否提前返回」"),
            )
        };
        let disputed = BTreeMap::from([("answer".to_string(), 1)]);
        let mut history = ledger::Ledger::default();
        history.reject(&draft, &gap(&bind(&a)));
        let blocked = |h: &ledger::Ledger, raw: &str| {
            unsupported_reopens(h, &m, &draft, raw, &disputed).contains("answer")
        };
        let omission = |citation: &str, impact: &str| {
            reject("answer", &format!("[GAP]「{citation}」影响：{impact}。建议：标明位置。"))
        };
        let mut lines = ledger::Ledger::default();
        lines.reject_with_material(&m, &draft, &omission(&bind(&a), "未引用第 42 行"));
        let wider = omission(&span, "漏掉了第 42 行");
        assert!(blocked(&lines, &wider));
        lines.reject_with_material(&m, &draft, &wider);
        assert_eq!(lines.reasons("answer").count(), 2);
        assert!(!blocked(&lines, &omission(&bind(&b), "未引用第 43 行")));
        assert!(blocked(&lines, &omission(&bind(&b), "未引用第 42 行")));
        assert!(blocked(&history, &gap(&bind(&a))));
        assert!(!blocked(&history, &gap(&bind(&b))));
        assert!(!blocked(&history, &gap(&span)));
        assert!(blocked(&history, &gap(&format!("{}x", bind(&b)))));
        let fact = |quote: &str| {
            reject(
                "answer",
                &format!("[FACT]「{quote}」「{}」影响：条件错误", bind(&b)),
            )
        };
        assert!(blocked(&history, &fact("已经删除的原文")));
        assert!(!blocked(&history, &fact("根据当前分支判断是否提前返回")));
        for citation in ["other.c:43:free(x);", "不存在的源码内容", "if (x) return;"] {
            let raw = reject(
                "answer",
                &format!("[FACT]「根据当前分支判断是否提前返回」「{citation}」影响：条件错误"),
            );
            assert!(blocked(&history, &raw), "{citation}");
        }
        history.reject(&draft, &gap(&bind(&b)));
        assert!(blocked(&history, &gap(&bind(&format!("{b},{a}")))));
        assert!(blocked(&history, &gap(&span)));
        let mut replay = ledger::Ledger::default();
        replay.reject(&draft, &gap(&span));
        assert!(blocked(&replay, &gap(&bind(&a))));
        assert!(blocked(&replay, &gap("if (x) return;")));
        assert!(blocked(&replay, &gap("a.c:43:free(x);")));
        assert!(!blocked(
            &ledger::Ledger::default(),
            &gap("a.c:43:free(x);")
        ));
        assert!(blocked(&replay, &fact("根据当前分支判断是否提前返回")));
    }

    #[tokio::test]
    async fn stale_quote_cannot_be_replayed_or_removed_to_unlock_the_field() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let first = reject(
            "answer",
            "原文「根据当前分支判断是否提前返回」没有说明判定条件",
        );
        let baseline = ReviewBaseline::capture(dir.path(), &vars, &first, None)
            .await
            .unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["answer"] = json!("输入非空时直接返回，否则继续处理。");
        vars.insert("article_draft".into(), draft.to_string());
        let stale = baseline.reopened(&vars, &first).unwrap();
        assert!(stale.unsupported.contains("answer"));
        let missing = reject("answer", "仍然缺少条件");
        let retry = baseline
            .reopened_after(&vars, &missing, &stale.disputed)
            .unwrap();
        assert!(retry.unsupported.contains("answer"));
        let current = reject("answer", "「输入非空时直接返回」需要说明输入的类型");
        assert!(baseline
            .reopened_after(&vars, &current, &stale.disputed)
            .unwrap()
            .unsupported
            .is_empty());
        assert!(baseline.reopened(&vars, &current).is_none());
        let comparison = reject(
            "answer",
            "把「根据当前分支判断是否提前返回」改为「输入非空时直接返回」仍不完整",
        );
        assert!(baseline.reopened(&vars, &comparison).is_none());
        let mut tampered = vars.clone();
        tampered.get_mut("material").unwrap().push(' ');
        assert!(baseline.reopened(&tampered, &first).is_none());
    }

    #[tokio::test]
    async fn inactive_fields_need_new_evidence_and_unrelated_findings_survive() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let first = reject("answer", "源码「if (x) return;」应说明条件");
        let a = ReviewBaseline::capture(dir.path(), &vars, &first, None)
            .await
            .unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["answer"] = json!("输入非空时直接返回，否则继续处理。");
        vars.insert("article_draft".into(), draft.to_string());
        let recap = reject("recap", "说明释放顺序");
        let b = ReviewBaseline::capture(dir.path(), &vars, &recap, Some(&a))
            .await
            .unwrap();
        draft["recap"] = json!("先根据输入判断是否直接返回。");
        vars.insert("article_draft".into(), draft.to_string());
        for reason in [
            "再次检查条件",
            "原文「从未出现过的错误引文」",
            "旧证据 “if (x) return;”",
        ] {
            let raw = reject("answer", reason);
            assert!(b
                .reopened(&vars, &raw)
                .unwrap()
                .unsupported
                .contains("answer"));
        }
        for reason in [
            "原文「输入非空时直接返回」未标出类型",
            "核查源码 `free(x);` 的后续行为",
        ] {
            let raw = reject("answer", reason);
            assert!(b.reopened(&vars, &raw).unwrap().unsupported.is_empty());
        }
        let mixed = normalize(
            "VERDICT: REJECT\nFIX: answer | 旧证据「if (x) return;」\nFIX: recap | 说明释放顺序",
        )
        .unwrap();
        let check = b.reopened(&vars, &mixed).unwrap();
        assert!(check.unsupported.contains("answer"));
        assert_eq!(check.reconcile("VERDICT: PASS".into()), recap);
    }
}
