//! Narrow contradictions in editable experiment prose. Never infer a
//! control-flow edge from a word match or a partial lesson excerpt.
mod assert_inputs;
mod delegation;
pub(in crate::code2book) use delegation::{Prediction, MAX_FORWARDERS, forwards_at};
use super::*;
use regex::Regex;
use std::sync::LazyLock;

static CHECK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([0-9]+)(?:[-–—]([0-9]+))?\s*行的?(?:溢出|条件|分支|边界|参数|空指针)?(?:检查|判断|判定|执行|调用|赋值|返回|断言)").unwrap()
});
static ABOVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)([A-Za-z_][A-Za-z_0-9]*)\s*(?:改为|设置为)?\s*(?:>|超过|大于|越过)\s*([A-Za-z_][A-Za-z_0-9]*)(?:[^A-Za-z_0-9]|$)").unwrap()
});
static FAILURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:assert|断言)\s*(?:先|会|首先)?失败").unwrap());

fn claims_failure(observe: &str) -> bool {
    let Some(hit) = FAILURE.find(observe) else {
        return false;
    };
    let prefix = observe[..hit.start()]
        .rsplit(['，', '。', '；', ',', ';'])
        .next()
        .unwrap_or_default();
    !prefix.contains(['不', '未', '无', '否', '没']) && !prefix.contains("避免")
}

// Use only positions already resolved by the citation checker. Never
// reinterpret a foreign, unknown or multi-line citation as a local line.
pub(super) fn located_returns(
    lines: &mut ReferenceLines<'_>,
    survey: &Survey,
    source: &Source,
    text: &str,
    locations: &[(usize, &str, usize)],
) -> Option<String> {
    if locations.is_empty() || (!text.contains("true") && !text.contains("false")) {
        return None;
    }
    let mut normalized = String::new();
    let mut offset = 0;
    for hit in EXPERIMENT_FILE.captures_iter(text) {
        let range = hit.get(3)?;
        let (_, _, line) = locations
            .iter()
            .find(|(pos, path, _)| *pos == range.start() && *path == source.path)?;
        normalized.push_str(&text[offset..hit.get(0)?.start()]);
        normalized.push_str(&format!("第 {line} 行"));
        offset = range.end();
    }
    normalized.push_str(&text[offset..]);
    let span = indexed_definition(survey, source)?;
    if span.end.checked_sub(span.start)? >= MAX_REPAIR_FUNCTION_LINES {
        return None;
    }
    let raw = lines.pinned(lines.cwd?, survey, &source.path).ok()?;
    return_facts::branches::conflict(&function_text(raw, &span)?, source, &span, &normalized)
}

fn function_text(raw: &str, span: &Definition) -> Option<String> {
    let count = span.end.checked_sub(span.start)?.checked_add(1)?;
    Some(
        raw.lines()
            .skip(span.start.checked_sub(1)?)
            .take(count)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

// A copied control experiment can differ only by a leading line locator.
// Do not discard numbers inside the actual result or infer semantic similarity.
fn repeats_control(observe: &str, other: &Contrast) -> bool {
    static LOCATOR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(核对|观察|验证)\s*第\s*[0-9]+\s*行(?:[与和、]第\s*[0-9]+\s*行)*").unwrap()
    });
    let Some(rest) = observe.trim().strip_prefix(other.condition.trim()) else { return false };
    let result = rest.trim_start_matches(['，', ',', '。', '；', ';', ' ']);
    let expected = other.observe.trim();
    !other.condition.trim().is_empty() && !expected.is_empty() && rest != result
        && (result == expected || LOCATOR.replace(result, "$1") == expected)
}

fn inherited_guard(survey: &Survey, article: &Article) -> bool {
    let Some(iteration) = &survey.iteration else { return false };
    if iteration.targets.is_empty() || iteration.targets.contains(&article.key)
        || !iteration.ledger.as_ref().is_some_and(|l| l.approved(&article.key))
    {
        return false;
    }
    let Some(seed) = &survey.prior_outline else { return false };
    decode::<Outline>(iteration.baseline(seed)).is_ok_and(|outline| {
        outline_articles(&outline).any(|original| original == article)
    })
}

pub(super) fn check(
    lines: &mut ReferenceLines<'_>,
    survey: &Survey,
    definitions: &Definitions<'_>,
    article: &Article,
    field: &str,
    text: &str,
) -> Option<String> {
    let source = &article.source;
    let coverage = article.coverage.as_ref()?;
    let (condition, observe) = if field.starts_with("coverage.contrast.") {
        let c = coverage.contrast.as_ref()?;
        (&c.condition, &c.observe)
    } else {
        (&coverage.condition, &coverage.observe)
    };
    if field == "coverage.observe" {
        if let Some(other) = coverage.contrast.as_ref() {
            if condition.trim() != other.condition.trim() && repeats_control(observe, other) {
                return Some("主例的观察完整复述了对照条件和对照结果，请只写主例条件下实际执行的操作与返回值".into());
            }
        }
    }
    let c = graph_language(&source.path).ok()? == "c";
    if c && field.ends_with(".observe") {
        let label = if field.starts_with("coverage.contrast.") { "对照" } else { "主例" };
        if let Some(reason) = shared_statements::experiment_inputs::conflict(label, condition, observe) {
            if !inherited_guard(survey, article) {
                return Some(reason);
            }
        }
    }
    if c && (text.contains("求值") || text.contains("跳过")) && !EXPERIMENT_FILE.is_match(text) {
        if let Some(reason) = lines.cwd.and_then(|cwd| {
            let raw = lines.pinned(cwd, survey, &source.path).ok()?;
            shared_statements::short_circuit::check(article, raw, text)
        }) {
            if !inherited_guard(survey, article) {
                return Some(reason);
            }
        }
    }
    if c && field.ends_with(".condition") {
        if observe.contains("返回") && observe.contains('E') {
            if let Some(reason) = lines.cwd.and_then(|cwd| {
                let raw = lines.pinned(cwd, survey, &source.path).ok()?;
                shared_statements::exits::missing_guard(article, raw, condition, observe)
            }) {
                // Keep newly detected pre-existing guard omissions visible in
                // the branch report. Repair them only on a targeted or full
                // review, or if this draft actually edits the article.
                if !inherited_guard(survey, article) {
                    return Some(reason);
                }
            }
        }
        if let Some(reason) = lines.cwd.and_then(|cwd| {
            argument_paths::boolean::named_path(cwd, survey, source, condition)
                .or_else(|| argument_paths::boolean::null_arguments(cwd, survey, source, condition))
        }) {
            return Some(reason);
        }
        if let Some(reason) = assert_inputs::check(lines, survey, source, condition, observe) {
            return Some(reason);
        }
    }
    if c && field.ends_with(".observe") {
        if let Some(reason) = delegation::pinned(lines, survey, definitions, article, text) {
            return Some(reason);
        }
    }
    if c {
        if let Some(reason) =
            shared_statements::guards::experiment(article, condition, observe, || {
                lines.pinned(lines.cwd?, survey, &source.path).ok()
            })
        {
            return Some(reason);
        }
    }
    let assertion = c && claims_failure(observe) && ABOVE.is_match(condition);
    let local = !EXPERIMENT_FILE.is_match(text);
    let branch_claim =
        local && text.contains('行') && (text.contains("true") || text.contains("false"));
    let check_lines = local && c && CHECK.is_match(text);
    if !assertion && !check_lines && !branch_claim {
        return None;
    }
    let span = indexed_definition(survey, source)?;
    let raw = lines.pinned(lines.cwd?, survey, &source.path).ok()?;
    let code = function_text(raw, &span)?;
    if branch_claim {
        if let Some(reason) = return_facts::branches::conflict(&code, source, &span, text) {
            return Some(reason);
        }
    }
    if check_lines {
        for hit in CHECK.captures_iter(text) {
            let start = hit[1].parse::<usize>().ok()?;
            let end = hit
                .get(2)
                .map_or(&hit[1], |m| m.as_str())
                .parse::<usize>()
                .ok()?;
            if start < span.start || end < start || end > span.end {
                continue;
            }
            if comments_only(&code, start - span.start, end - span.start)? {
                return Some(format!(
                    "固定版本 {}:{start}-{end} 只有注释，不能作为执行检查的证据，请核对实际语句行号",
                    source.path
                ));
            }
        }
    }
    if !assertion {
        return None;
    }
    let (guard, target) = unreachable(&code, condition, observe)?;
    let line = span.start + target;
    if !(source.start..=source.end).contains(&line) {
        return None;
    }
    Some(format!(
        "固定版本 {}:{} 的提前返回会截断该输入，无法到达第 {line} 行断言。请核对触发条件与实际返回路径",
        source.path,
        span.start + guard
    ))
}

fn comments_only(code: &str, lo: usize, hi: usize) -> Option<bool> {
    let tree = return_facts::parse_c(code)?;
    let mut found = false;
    for (row, line) in code.lines().enumerate().take(hi + 1).skip(lo) {
        if line.trim().is_empty() {
            continue;
        }
        let first = tree_sitter::Point::new(row, line.len() - line.trim_start().len());
        let last = tree_sitter::Point::new(row, line.trim_end().len());
        if tree
            .root_node()
            .named_descendant_for_point_range(first, last)?
            .kind()
            != "comment"
        {
            return Some(false);
        }
        found = true;
    }
    Some(found)
}

// Only accept a direct top-level return guard on the input, optionally
// wrapped by a branch hint. An OR is sufficient, an AND is not.
fn unreachable(code: &str, condition: &str, observe: &str) -> Option<(usize, usize)> {
    let hit = ABOVE.captures(condition)?;
    let (var, limit) = (&hit[1], &hit[2]);
    let expected = format!("{var}<={limit}");
    if !crate::learn_cite::contains_word(&observe.replace(' ', ""), &expected) {
        return None;
    }
    let brace = code.find('{')?;
    if !crate::learn_cite::contains_word(&code[..brace], var) {
        return None;
    }
    let body = format!("void test(){}", &code[brace..]);
    let tree = return_facts::parse_c(&body)?;
    let block = return_facts::definition(&tree, &body, "test")?.child_by_field_name("body")?;
    let text = |n: tree_sitter::Node<'_>| n.utf8_text(body.as_bytes()).ok();
    let offset = code[..brace].matches('\n').count();
    let mut guard = None;
    let mut cursor = block.walk();
    for n in block.named_children(&mut cursor) {
        if n.kind() == "comment" {
            continue;
        }
        if n.kind() == "if_statement" {
            let mut arm = n.child_by_field_name("consequence")?;
            if arm.kind() == "compound_statement" && arm.named_child_count() == 1 {
                arm = arm.named_child(0)?;
            }
            if arm.kind() == "return_statement" && n.child_by_field_name("alternative").is_none() {
                let mut cond = plain(n.child_by_field_name("condition")?)?;
                if cond.kind() == "call_expression"
                    && matches!(
                        text(cond.child_by_field_name("function")?)?,
                        "likely" | "unlikely"
                    )
                {
                    cond = argument(cond)?;
                }
                // Follow only the first operand of a disjunction. No proof
                // based on an operand that might never be evaluated.
                while op(cond, &body) == Some("||") {
                    cond = plain(cond.child_by_field_name("left")?)?;
                }
                if op(cond, &body) == Some(">") && text(cond.child_by_field_name("left")?)? == var {
                    let bound = text(cond.child_by_field_name("right")?)?;
                    if bound
                        .bytes()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                    {
                        guard = Some((offset + n.start_position().row, bound));
                        continue;
                    }
                }
            }
        }
        if may_change_input(n, &body, var) {
            return None;
        }
        let call = n
            .named_child(0)
            .filter(|c| n.kind() == "expression_statement" && c.kind() == "call_expression");
        if let (Some(call), Some((line, bound))) = (call, guard) {
            if text(call.child_by_field_name("function")?)? != "assert" {
                continue;
            }
            let mut test = argument(call)?;
            if op(test, &body) == Some("&&") {
                let order = plain(test.child_by_field_name("left")?)?;
                if op(order, &body) != Some("<")
                    || text(order.child_by_field_name("left")?)? != bound
                    || text(order.child_by_field_name("right")?)? != limit
                {
                    continue;
                }
                test = plain(test.child_by_field_name("right")?)?;
            } else if bound != limit {
                continue;
            }
            if op(test, &body) == Some("<=")
                && text(test.child_by_field_name("left")?)? == var
                && text(test.child_by_field_name("right")?)? == limit
            {
                return Some((line, offset + n.start_position().row));
            }
        }
    }
    None
}

fn plain(mut n: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    while n.kind() == "parenthesized_expression" {
        n = n.named_child(0)?;
    }
    Some(n)
}

fn argument(call: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let args = call.child_by_field_name("arguments")?;
    if args.named_child_count() != 1 {
        return None;
    }
    plain(args.named_child(0)?)
}

fn op<'s>(n: tree_sitter::Node<'_>, code: &'s str) -> Option<&'s str> {
    n.child_by_field_name("operator")?
        .utf8_text(code.as_bytes())
        .ok()
}

fn may_change_input(n: tree_sitter::Node<'_>, code: &str, var: &str) -> bool {
    if matches!(
        n.kind(),
        "assignment_expression" | "update_expression" | "pointer_expression"
    ) && n
        .utf8_text(code.as_bytes())
        .is_ok_and(|s| crate::learn_cite::contains_word(s, var))
    {
        return true;
    }
    let mut cursor = n.walk();
    let changed = n
        .named_children(&mut cursor)
        .any(|c| may_change_input(c, code, var));
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copied_control_must_include_both_setup_and_outcome() {
        let other: Contrast = serde_json::from_value(json!({
            "condition":"已初始化后调用入口", "observe":"核对两个分支均不成立"
        })).unwrap();
        for duplicate in ["已初始化后调用入口，核对两个分支均不成立",
            "已初始化后调用入口，核对第 260 行与第 265 行两个分支均不成立"] {
            assert!(repeats_control(duplicate, &other));
        }
        for distinct in ["核对两个分支均不成立", "已初始化后调用入口，核对第 260 行返回 1",
            "已初始化后调用入口，核对两个分支均不成立，随后返回 0"] {
            assert!(!repeats_control(distinct, &other));
        }
    }

    #[test]
    #[ignore = "requires LATTE_SURVEY_REPO and LATTE_SURVEY_BOOK"]
    fn inspect_saved_experiments() {
        let cwd = std::path::PathBuf::from(std::env::var_os("LATTE_SURVEY_REPO").unwrap());
        let id = std::env::var("LATTE_SURVEY_BOOK").unwrap();
        let book: Book =
            decode(&std::fs::read_to_string(cwd.join(book_store(&id))).unwrap()).unwrap();
        let raw = survey_pinned(&cwd, "").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        assert_eq!(book.revision, survey.revision);
        let mut errors = Vec::new();
        let mut candidate: Outline = decode(&encode(&book.outline).unwrap()).unwrap();
        if let Err(failure) = validate_outline_structure(
            &cwd,
            &survey,
            &mut candidate,
            &EvidenceInventory::default(),
            &mut CheckedCitations::default(),
        ) {
            errors.push(failure.message);
        }
        experiment_errors(
            Some(&cwd),
            outline_articles(&book.outline).enumerate(),
            Some(&survey),
            |_, _, msg| errors.push(msg),
        );
        for msg in &errors {
            println!("{msg}");
        }
        if let Some(first) = errors.first() {
            let check = format!("VERDICT: REJECT\n{first}");
            let draft = encode(&book.outline).unwrap();
            let review = outline_repair_for(&cwd, &draft, None, Some(&check), Some(&raw)).unwrap();
            for issue in review.issues {
                println!("repair {}", issue.target);
            }
        }
    }

    #[test]
    fn sibling_findings_wait_for_their_own_batch_but_never_survive_merge() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        std::fs::write(cwd.join("lib.c"),"int read_value(void) {\n /* first */\n return 1;\n}\nint write_value(void) {\n /* second */\n return 2;\n}\n").unwrap();
        git(cwd, &["add", "lib.c"]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        let raw = json!({"revision":rev.trim(),"topic":"test","format":"md",
        "files":{"lib.c":{"result":{"definitions":[
            {"path":"lib.c","symbol":"read_value","start":1,"end":4},
            {"path":"lib.c","symbol":"write_value","start":5,"end":8}
        ]}}}})
        .to_string();
        let survey: Survey = decode(&raw).unwrap();
        let draft = json!({"title":"书","promise":"目标","parts":[{"title":"编","goal":"目标",
            "chapters":[{"key":"sample","title":"章","goal":"目标","articles":[
                {"key":"read","title":"读取","question":"读取返回什么？",
                "source":{"path":"lib.c","symbol":"read_value","start":1,"end":4},
                "coverage":{"stages":["entry","state"],"condition":"读取输入","observe":"第 2 行的返回"}},
                {"key":"write","title":"写入","question":"写入返回什么？",
                "source":{"path":"lib.c","symbol":"write_value","start":5,"end":8},
                "coverage":{"stages":["branch","result"],"condition":"写入输入","observe":"第 6 行的返回",
                "contrast":{"condition":"再次写入","observe":"记录结果"}}}
            ]}]}]}).to_string();
        let inv = EvidenceInventory::default();
        let err = validate_outline(cwd, &survey, &mut decode(&draft).unwrap(), &inv).unwrap_err();
        let check = format!("VERDICT: REJECT\n{err}");
        let repair = outline_repair_for(cwd, &draft, None, Some(&check), Some(&raw)).unwrap();
        let batches = repair.prose_batches(cwd, &draft, &raw, None, &inv).unwrap();
        assert_eq!(batches.len(), 2);
        let patch = |key: &str, line| {
            json!({"articles":[{"key":key,"coverage":{"observe":format!("检查第 {line} 行的返回")}}]}).to_string()
        };
        // A new Git tree can leave every excerpt and the rendered prompt
        // unchanged. A receipt must still belong to its own pinned inputs.
        let digest = |batch: &prose::ProseBatch| batch.receipt_digest(&batch.prompt);
        let first = &batches[0];
        let saved = digest(first);
        assert_ne!(saved, digest(&batches[1]));
        assert_ne!(saved, first.receipt_digest("different task"));
        let same = repair.prose_batches(cwd, &draft, &raw, None, &inv).unwrap();
        assert_eq!(saved, digest(&same[0]));
        std::fs::write(cwd.join("other.txt"), "new tree").unwrap();
        git(cwd, &["add", "other.txt"]).unwrap();
        let tree = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        let changed = raw.replace(rev.trim(), tree.trim());
        let next = repair
            .prose_batches(cwd, &draft, &changed, None, &inv)
            .unwrap();
        assert_eq!(first.prompt, next[0].prompt);
        assert_ne!(saved, digest(&next[0]));
        let edit = patch("read", 3);
        assert!(
            first
                .check(cwd, &draft, &changed, &edit, &inv, None)
                .unwrap_err()
                .contains("证据已变化")
        );
        assert!(
            next[0]
                .check(cwd, &draft, &changed, &edit, &inv, None)
                .is_ok()
        );
        let extra =
            json!({"$supplemental":{"write":[]}, "$supplement_version":outline_version(&draft),
            "write":{"note":"only the second article changed"}})
            .to_string();
        let enriched = repair
            .prose_batches(cwd, &draft, &raw, Some(&extra), &inv)
            .unwrap();
        assert_eq!(first.prompt, enriched[0].prompt);
        assert_eq!(saved, digest(&enriched[0]));
        assert_ne!(digest(&batches[1]), digest(&enriched[1]));
        first
            .check(cwd, &draft, &raw, &edit, &inv, Some(&extra))
            .unwrap();
        let local = r#"{"$supplemental":{"read":[]}}"#;
        let scoped = repair
            .prose_batches(cwd, &draft, &raw, Some(local), &inv)
            .unwrap();
        assert_eq!(first.prompt, scoped[0].prompt);
        assert_ne!(saved, digest(&scoped[0]));
        assert_eq!(digest(&batches[1]), digest(&scoped[1]));
        assert!(
            first
                .check(cwd, &draft, &raw, &edit, &inv, Some(local))
                .unwrap_err()
                .contains("证据已变化")
        );
        let mut updated = inv.clone();
        updated.0.insert("write".into(), vec![]);
        first
            .check(cwd, &draft, &raw, &edit, &updated, None)
            .unwrap();
        updated.0.insert("read".into(), vec![]);
        assert!(
            first
                .check(cwd, &draft, &raw, &edit, &updated, None)
                .unwrap_err()
                .contains("证据已变化")
        );
        let mut rows = vec![];
        for (i, key, wrong, right) in [(0, "read", 2, 3), (1, "write", 6, 7)] {
            let check = |line| batches[i].check(cwd, &draft, &raw, &patch(key, line), &inv, None);
            assert!(check(wrong).unwrap_err().contains("只有注释"));
            let edit = check(right).unwrap();
            assert_eq!(edit, check(right).unwrap());
            rows.extend(edit);
        }
        let apply = |rows: &[Value]| {
            repair.apply(
                cwd,
                &draft,
                &raw,
                &json!({"articles":rows}).to_string(),
                &inv,
                None,
            )
        };
        assert!(apply(&rows[..1]).is_err());
        let merged = apply(&rows).unwrap();
        assert!(!review::issue_ledger(&merged).unwrap().is_empty());
        // A stale finding cannot excuse another error on the same sibling.
        let mut stale = repair.clone();
        stale.issues[1].requirement = "早期版本的诊断".into();
        let other = stale.prose_batches(cwd, &draft, &raw, None, &inv).unwrap();
        assert_eq!(first.prompt, other[0].prompt);
        assert_ne!(saved, digest(&other[0]));
        assert!(
            other[0]
                .check(cwd, &draft, &raw, &patch("read", 3), &inv, None)
                .unwrap_err()
                .contains("只有注释")
        );
        rows[1]["coverage"]["observe"] = json!("检查第 6 行的返回");
        assert!(apply(&rows).unwrap_err().contains("只有注释"));
    }

    // Export only the workflow's own repair prompts and replay external
    // responses through the same batch and final checks as a resumed draft.
    #[tokio::test]
    #[ignore = "requires a pinned survey, saved book and LATTE_REPAIR_DIR"]
    async fn replay_saved_prose_repairs() {
        let cwd = std::path::PathBuf::from(std::env::var_os("LATTE_SURVEY_REPO").unwrap());
        let id = std::env::var("LATTE_SURVEY_BOOK").unwrap();
        let dir = std::path::PathBuf::from(std::env::var_os("LATTE_REPAIR_DIR").unwrap());
        let book: Book =
            decode(&std::fs::read_to_string(cwd.join(book_store(&id))).unwrap()).unwrap();
        // A planner upgrade may change slots even for identical Git bytes.
        // Keep the original route and refresh only the new source fact index.
        let mut survey: Survey =
            decode(&std::fs::read_to_string(dir.join("survey.json")).unwrap()).unwrap();
        let current: Survey = decode(&survey_pinned(&cwd, "").unwrap()).unwrap();
        assert_eq!(book.revision, survey.revision);
        assert_eq!(current.revision, survey.revision);
        if let (Some(saved), Some(now)) = (&mut survey.route, current.route) {
            saved.boolean_callees = now.boolean_callees;
        }
        let raw = encode(&survey).unwrap();
        let draft = encode(&book.outline).unwrap();
        let mut candidate = book.outline;
        let error =
            validate_outline(&cwd, &survey, &mut candidate, &Default::default()).unwrap_err();
        let check = format!("VERDICT: REJECT\n{error}");
        let review = outline_repair_for(&cwd, &draft, None, Some(&check), Some(&raw)).unwrap();
        let inventory = review
            .collect_evidence(&cwd, &draft, &raw, None)
            .await
            .unwrap();
        let batches = review
            .prose_batches(&cwd, &draft, &raw, None, &inventory)
            .unwrap();
        assert!(!batches.is_empty());
        for (i, batch) in batches.iter().enumerate() {
            println!("batch {i} {:?} bytes {}", batch.keys, batch.prompt.len());
            let path = dir.join(format!("prompt-{i}"));
            if path.exists() {
                assert_eq!(
                    std::fs::read_to_string(path).unwrap(),
                    batch.prompt,
                    "stale repair prompt"
                );
            } else {
                std::fs::write(path, &batch.prompt).unwrap();
            }
        }
        if std::env::var_os("LATTE_EXPORT_ONLY").is_some() {
            return;
        }
        let mut rows = vec![];
        for (i, batch) in batches.iter().enumerate() {
            let response = std::fs::read_to_string(dir.join(format!("response-{i}"))).unwrap();
            let checked = batch
                .check(&cwd, &draft, &raw, &response, &inventory, None)
                .unwrap();
            assert_eq!(
                checked,
                batch
                    .check(&cwd, &draft, &raw, &response, &inventory, None)
                    .unwrap()
            );
            rows.extend(checked);
        }
        let patch = json!({"articles":rows}).to_string();
        let merged = review
            .apply(&cwd, &draft, &raw, &patch, &inventory, None)
            .unwrap();
        let mut revised: Outline = decode(&merged).unwrap();
        validate_outline(&cwd, &survey, &mut revised, &inventory).unwrap();
        planning::check(&survey, &revised).unwrap();
        assert!(
            review
                .apply(&cwd, &merged, &raw, &patch, &inventory, None)
                .is_err()
        );
        println!("revalidated {} batches, {} rows", batches.len(), rows.len());
    }

    #[test]
    fn resolves_pinned_return_claims_before_checking_each_statement() {
        let survey: Survey = serde_json::from_value(json!({"revision":"pinned","topic":"test","format":"md",
            "files":{"src/lib.py":{"result":{"definitions":[{"path":"src/lib.py","symbol":"run","start":1,"end":4}]}}}
        })).unwrap();
        let article: Article =
            serde_json::from_value(json!({"key":"run","title":"入口","question":"何时退出？",
          "source":{"path":"src/lib.py","symbol":"run","start":1,"end":3},
          "coverage":{"stages":["branch"],"condition":"普通输入","observe":"观察返回值"}}))
            .unwrap();
        let mut lines = ReferenceLines::new(Some(Path::new(".")));
        lines.pinned_files.insert(
            "src/lib.py".into(),
            "def run(x):\n    if x:\n        return True\n    return False".into(),
        );
        let index = indexed_definitions(&survey);
        let mut check = |text| {
            experiment_reference_error(
                &survey,
                &index,
                &article,
                "coverage.observe",
                text,
                &mut lines,
            )
        };
        for bad in [
            "第 3 行返回 true。第 4 行返回 true",
            "第 3 行返回 false？第 4 行返回 true。",
            "src/lib.py:3 返回 false",
            "lib.py:2 条件成立则返回 true，观察不到 src/lib.py:3 的返回",
            "满足前提，并且 2 行的判断（若条件成立则返回 true，观察不到 3 行的返回路径）",
            "第 2 行条件成立则返回 true，观察不到第 4 行的返回；第 2 行条件成立则返回 true，观察不到第 3 行的返回",
        ] {
            assert!(check(bad).is_some_and(|s| s.contains("矛盾")), "{bad}");
        }
        for ok in [
            "第 3 行返回 true。第 4 行返回 false",
            "第 3 行返回 false？",
            "src/lib.py:3-4 返回 false",
            "other.py:3 返回 false",
            "第 3 行返回 false 的说法有误",
            "假设输入改变，第 3 行返回 false",
        ] {
            assert!(check(ok).is_none(), "{ok}");
        }
    }

    #[test]
    fn validates_paired_fields_and_accepts_a_corrected_experiment() {
        let survey:Survey=serde_json::from_value(json!({"revision":"pinned","topic":"test","format":"md",
            "files":{"lib.c":{"result":{"definitions":[{"path":"lib.c","symbol":"run","start":1,"end":6}]}}}
        })).unwrap();
        let mut article: Article =
            serde_json::from_value(json!({"key":"run","title":"入口","question":"何时退出？",
          "source":{"path":"lib.c","symbol":"run","start":3,"end":6},
          "coverage":{"stages":["branch"],"condition":"普通输入","observe":"第 3 行的检查",
            "contrast":{"condition":"传入 n > LIMIT","observe":"断言失败（n <= LIMIT）"}}}))
            .unwrap();
        let mut lines = ReferenceLines::new(Some(Path::new(".")));
        lines.pinned_files.insert("lib.c".into(),"int run(int n) {\n if (n > LIMIT) return -1;\n /* check */\n assert(n <= LIMIT);\n return n;\n}".into());
        let index = indexed_definitions(&survey);
        let mut invalid = |a: &Article| {
            a.review_fields()
                .filter(|(field, text)| {
                    field.starts_with("coverage.")
                        && experiment_reference_error(&survey, &index, a, field, text, &mut lines)
                            .is_some()
                })
                .map(|(f, _)| f)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            invalid(&article),
            [
                "coverage.observe",
                "coverage.contrast.condition",
                "coverage.contrast.observe"
            ]
        );
        let c = article.coverage.as_mut().unwrap();
        c.observe = "第 4 行的检查".into();
        c.contrast.as_mut().unwrap().observe = "提前返回，不会触发断言失败（n <= LIMIT）".into();
        assert!(invalid(&article).is_empty());
    }

    #[test]
    fn distinguishes_comment_ranges_from_executable_checks() {
        let code = "int f() {\n /*\n  * reason\n  */\n return 0; /* result */\n}";
        assert_eq!(comments_only(code, 2, 3), Some(true));
        assert_eq!(comments_only(code, 2, 4), Some(false));
        assert_eq!(comments_only(code, 4, 4), Some(false));
    }

    #[test]
    fn proves_only_an_unconditional_exit_before_the_claimed_assertion() {
        let code = "int allocate(int bytes) {\nif (unlikely((bytes > FAST) || !ready)) { return slow(bytes); }\nassert((FAST < MAX) && (bytes <= MAX));\nreturn 1;\n}";
        let input = "把 bytes 改为越过 MAX 后调用";
        let claim = "核对哪条 assert 先失败（bytes <= MAX）";
        assert_eq!(unreachable(code, input, claim), Some((1, 2)));
        for other in [
            code.replace("||", "&&"),
            code.replace("if (", "bytes -= 1; if ("),
            code.replace("if (", "adjust(&bytes); if ("),
            code.replace("if (", "if (ready) if ("),
            code.replace("return slow", "slow"),
            code.replace("FAST < MAX", "OTHER < MAX"),
        ] {
            assert_eq!(unreachable(&other, input, claim), None);
        }
        assert_eq!(unreachable(code, input, "提前返回，未触发断言"), None);
    }
}
