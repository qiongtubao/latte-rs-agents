//! Local branch evidence only. Reaching the test is a prerequisite;
//! the test alone never proves that an input reaches this point.
use super::*;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Guard {
    line: usize,
    flag: String,
    required: bool,
}

// Only the first statement of a direct arm. A prior write, goto, call
// or loop could otherwise change the flag or bypass the test.
pub(super) fn guard(stmt: Node<'_>, raw: &str) -> Option<Guard> {
    let mut arm = stmt;
    if let Some(block) = stmt.parent().filter(|n| n.kind() == "compound_statement") {
        let mut cursor = block.walk();
        let first = block.named_children(&mut cursor).find(|n| !n.is_extra())?;
        if first != stmt {
            return None;
        }
        arm = block;
    }
    let parent = arm.parent()?;
    let (branch, positive) = match parent.kind() {
        "else_clause" => (parent.parent()?, false),
        "if_statement" if parent.child_by_field_name("consequence")? == arm => (parent, true),
        _ => return None,
    };
    if branch.kind() != "if_statement" || branch.has_error() {
        return None;
    }
    let mut test = branch.child_by_field_name("condition")?;
    let mut required = positive;
    loop {
        match test.kind() {
            "parenthesized_expression" => test = test.named_child(0)?,
            "unary_expression"
                if &raw[test.child_by_field_name("operator")?.byte_range()] == "!" =>
            {
                required = !required;
                test = test.child_by_field_name("argument")?;
            }
            "identifier" | "field_expression" => break,
            _ => return None,
        }
    }
    let flag = raw[test.byte_range()]
        .split_whitespace()
        .collect::<String>();
    if flag.len() > 100 || !TARGET.is_match(&flag) {
        return None;
    }
    Some(Guard {
        line: branch.start_position().row + 1,
        flag,
        required,
    })
}

impl Guard {
    fn state(&self) -> &'static str {
        if self.required {
            "真"
        } else {
            "假"
        }
    }
    fn note(&self, line: usize, write: &Write) -> String {
        format!(
            "到达第 {} 行判断时，{} 为{}才执行第 {line} 行的 {} = {}，取反时跳过该行。",
            self.line,
            self.flag,
            self.state(),
            write.target,
            write.value
        )
    }
}

// Read each pinned file once per projection and reuse its parsed definitions
// across all slices. Legacy outlines and task snapshots stay untouched.
pub(in crate::code2book) fn guides(cwd: &Path, book: &Book) -> BTreeMap<String, Vec<String>> {
    let mut files = BTreeMap::<&str, Vec<&Article>>::new();
    for a in outline_articles(&book.outline) {
        if a.coverage.is_some() && graph_language(&a.source.path).ok() == Some("c") {
            files.entry(&a.source.path).or_default().push(a);
        }
    }
    let mut notes = BTreeMap::<String, Vec<String>>::new();
    for (path, articles) in files {
        let Ok(raw) = pinned_source_text(cwd, &book.revision, path, MAX_TARGET_SOURCE_BYTES) else {
            continue;
        };
        let Ok(sites) = symbols::index("c", &raw) else {
            continue;
        };
        let Some(tree) = return_facts::parse_c(&raw) else {
            continue;
        };
        let mut seen = BTreeSet::new();
        for a in articles {
            let Some(site) = defining_site(&sites, &a.source) else {
                continue;
            };
            if !seen.insert(site.byte_end()) {
                continue;
            }
            let Some(function) = site.syntax_node(&tree) else {
                continue;
            };
            for (line, write) in collect(&book.outline, a, function, &raw).writes {
                if let Some(g) = &write.guard {
                    notes
                        .entry(write.lesson.clone())
                        .or_default()
                        .push(g.note(line, &write));
                }
            }
        }
    }
    notes
}

static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"^(?:当)?\s*([A-Za-z_][.A-Za-z_0-9>→\-]*)\s*为\s*(真|假|true|false)(?:时)?[，,]?\s*",
        r"(?:会|将|必定|一定)?执行第\s*([0-9]+)\s*行(?:的(?:写入|赋值))?$"
    ))
    .unwrap()
});

fn claims<'a>(
    condition: &'a str,
    observe: &'a str,
) -> impl Iterator<Item = (String, bool, usize)> + 'a {
    let pair = format!(
        "{}，{}",
        condition.trim_end_matches('。'),
        observe.trim_end_matches('。')
    );
    let parse = |s: &str| {
        let hit = CLAIM.captures(s.trim())?;
        Some((
            hit[1].replace('→', "->"),
            matches!(&hit[2], "真" | "true"),
            hit[3].parse().ok()?,
        ))
    };
    parse(&pair)
        .into_iter()
        .chain(observe.split(['。', '；', '\n']).filter_map(parse))
}

pub(in crate::code2book) fn experiment<'a>(
    article: &Article,
    condition: &str,
    observe: &str,
    raw: impl FnOnce() -> Option<&'a str>,
) -> Option<String> {
    if !observe.contains("执行第") {
        return None;
    }
    let mut claims = claims(condition, observe).peekable();
    claims.peek()?;
    let raw = raw()?;
    let sites = symbols::index("c", raw).ok()?;
    let tree = return_facts::parse_c(raw)?;
    let function = defining_site(&sites, &article.source)?.syntax_node(&tree)?;
    let index = collect_slices(&[article], function, raw);
    for (flag, value, line) in claims {
        if article
            .supporting_sources
            .iter()
            .any(|s| s.path != article.source.path && (s.start..=s.end).contains(&line))
        {
            continue;
        }
        if let Some(reason) = index
            .writes
            .get(&line)
            .and_then(|w| contradiction(w, line, &flag, value))
        {
            return Some(reason);
        }
    }
    None
}

pub(super) fn prose(m: &Material, text: &str) -> Option<String> {
    for (flag, value, line) in claims("", text) {
        if article_contract::locations::overlaps_other_file(m, line) {
            continue;
        }
        let Some(w) = m.shared_writes.get(&line) else {
            continue;
        };
        if let Some(reason) = contradiction(w, line, &flag, value) {
            return Some(reason);
        }
    }
    None
}

fn contradiction(write: &Write, line: usize, flag: &str, value: bool) -> Option<String> {
    let guard = write.guard.as_ref()?;
    (guard.flag == flag && guard.required != value).then(|| guard.note(line, write))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn article() -> Article {
        serde_json::from_value(
            json!({"key":"publish","title":"结果","question":"何时写入？",
            "source":{"path":"demo.c","symbol":"publish","start":1,"end":7}}),
        )
        .unwrap()
    }
    const CODE:&str="void publish(struct options *opts, int *out) {\n if (!opts->ready) {\n  *out = 0;\n } else {\n  *out = 1;\n }\n}";
    #[test]
    fn pairs_true_and_false_arms_without_forcing_an_open_observation() {
        let a = article();
        let check = |c, o| experiment(&a, c, o, || Some(CODE));
        assert!(check("opts->ready 为真", "执行第 3 行的赋值")
            .unwrap()
            .contains("为假"));
        assert!(check("opts→ready 为假", "执行第 5 行")
            .unwrap()
            .contains("为真"));
        assert!(check("opts->ready 为真", "执行第 5 行").is_none());
        assert!(check("opts->ready 为真", "观察是否执行第 3 行").is_none());
        assert!(check("other 为真", "执行第 3 行").is_none());
        assert!(check("", "opts->ready 为真时执行第 3 行？").is_none());
        let index = collect_slices(
            &[&a],
            return_facts::definition(&return_facts::parse_c(CODE).unwrap(), CODE, "publish")
                .unwrap(),
            CODE,
        );
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.shared_writes = index.writes;
        assert!(conflict(&m, "opts->ready 为真时执行第 3 行。").is_some());
        assert!(conflict(&m, "opts->ready 为假时执行第 3 行。").is_none());
    }
    #[test]
    fn skip_compound_conditions_and_intervening_statements() {
        for raw in [
            CODE.replace("!opts->ready", "!opts->ready || retry"),
            CODE.replace("*out = 0;", "change(opts);\n  *out = 0;"),
        ] {
            let tree = return_facts::parse_c(&raw).unwrap();
            let func = return_facts::definition(&tree, &raw, "publish").unwrap();
            let writes = collect_slices(&[&article()], func, &raw).writes;
            assert!(writes.values().all(|w| w.value != "0"));
        }
    }
}
