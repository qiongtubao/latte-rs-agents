//! Check claims about a cited function's own return value, independently
//! of results it observes, prints or asserts about its callees.
use super::*;
use argument_paths::scope::Signature;
use std::sync::LazyLock;

fn claims(text: &str) -> impl Iterator<Item = &str> {
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[^A-Za-z0-9_:.])`?([A-Za-z_][A-Za-z0-9_]*)(?:\(\))?`?\s*",
            r"(?:的\s*返回值\s*(?:如何|怎样|怎么|随|会随|发生|产生)\s*(?:[^，。；！？\n]{0,32}?(?:变化|改变|不同))",
            r"|(?:与|和|及)\s*`?([A-Za-z_][A-Za-z0-9_]*)(?:\(\))?`?\s*的(?:取值关系|布尔返回值|返回值变化)",
            r"|返回的\s*(?:布尔|整数|数值|字符串)(?:类型的)?(?:结果|返回值|值)",
            r"|(?:的\s*返回值\s*(?:是|为)|返回)\s*`?(?:true|false|布尔值|布尔类型)(?:[，。；！？、,.!?\s`]|$))"
        )).unwrap()
    });
    CLAIM
        .captures_iter(text)
        .filter_map(move |hit| {
            let name = hit.get(1)?;
            if ["不变", "不随", "不发生", "不会", "是否", "无关"]
                .iter()
                .any(|w| hit[0].contains(w))
                || text[hit.get(0)?.end()..].trim_start().starts_with("吗")
            {
                return None;
            }
            let before = text[..name.start()]
                .rsplit(['。', '！', '；', '，', '？', '\n'])
                .next()?;
            if [
                "并非",
                "不是",
                "不能",
                "不会",
                "是否",
                "假设",
                "如果",
                "误以为",
                "并不",
                "没有",
            ]
            .iter()
            .any(|w| before.contains(w))
            {
                return None;
            }
            Some([Some(name.as_str()), hit.get(2).map(|other| other.as_str())])
        })
        .flatten()
        .flatten()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Fact {
    Unit,
    WholeNumber,
}

// Only a complete expression on the original &str parameter proves this.
// A similarly named free call, custom FromStr, or transformed receiver does not.
fn whole_number(
    item: tree_sitter::Node<'_>,
    params: &[tree_sitter::Node<'_>],
    raw: &str,
    ty: &str,
) -> Option<()> {
    let [param] = params else { return None };
    if !matches!(
        ty,
        "u8" | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
    ) {
        return None;
    }
    let id = param.child_by_field_name("pattern")?;
    if id.kind() != "identifier" {
        return None;
    }
    let body = item.child_by_field_name("body")?;
    let mut nodes = body
        .named_children(&mut body.walk())
        .filter(|n| !n.is_extra())
        .collect::<Vec<_>>();
    if nodes.len() != 1 {
        return None;
    }
    let expr = nodes.pop()?;
    let outer = expr.child_by_field_name("function")?;
    let args = expr.child_by_field_name("arguments")?;
    if expr.kind() != "call_expression"
        || outer.kind() != "field_expression"
        || &raw[outer.child_by_field_name("field")?.byte_range()] != "unwrap_or"
        || args.named_child_count() != 1
        || args.named_child(0)?.kind() != "integer_literal"
    {
        return None;
    }
    let inner = outer.child_by_field_name("value")?;
    if inner.kind() != "call_expression"
        || inner.child_by_field_name("arguments")?.named_child_count() != 0
    {
        return None;
    }
    let mut method = inner.child_by_field_name("function")?;
    if method.kind() == "generic_function" {
        let types = method.child_by_field_name("type_arguments")?;
        if types.named_child_count() != 1 || &raw[types.named_child(0)?.byte_range()] != ty {
            return None;
        }
        method = method.child_by_field_name("function")?;
    }
    (method.kind() == "field_expression"
        && &raw[method.child_by_field_name("field")?.byte_range()] == "parse"
        && raw[method.child_by_field_name("value")?.byte_range()] == raw[id.byte_range()])
    .then_some(())
}

// A delimited input can be a valid failure case. Only flag claims that
// the function itself splits, counts or recurses.
fn number_claims(text: &str) -> impl Iterator<Item = &str> {
    text.split(['，', '。', '；', '、', '！', '？', '\n'])
        .filter(|clause| {
            let counting = clause.contains("分隔文本")
                && ["条目数", "计数", "统计"]
                    .iter()
                    .any(|w| clause.contains(w));
            (counting
                || ["递归", "循环计数", "按分隔符切分", "按分隔符分割"]
                    .iter()
                    .any(|w| clause.contains(w)))
                && ![
                    "不", "无", "没有", "是否", "并非", "假设", "如果", "还是", "而非", "避免",
                    "吗", "未",
                ]
                .iter()
                .any(|w| clause.contains(w))
        })
}

fn definitions(raw: &str) -> BTreeMap<&str, Option<(usize, usize, Fact)>> {
    let mut defs = BTreeMap::new();
    let Some(tree) = symbols::parser_for("rust")
        .ok()
        .and_then(|mut p| p.parse(raw, None))
    else {
        return defs;
    };
    let root = tree.root_node();
    if root.has_error() {
        return defs;
    }
    for item in root
        .named_children(&mut root.walk())
        .filter(|n| n.kind() == "function_item")
    {
        let Some(id) = item.child_by_field_name("name") else {
            continue;
        };
        let name = &raw[id.byte_range()];
        if defs.insert(name, None).is_some() {
            continue;
        }
        // A procedural attribute can replace the declared signature.
        let mut previous = item.prev_named_sibling();
        let mut uncertain = false;
        while let Some(node) = previous {
            if !node.is_extra() {
                if node.kind() != "attribute_item" {
                    break;
                }
                if &raw[node.byte_range()] != "#[test]" {
                    uncertain = true;
                    break;
                }
            }
            previous = node.prev_named_sibling();
        }
        if uncertain {
            continue;
        }
        let Some(params) = item.child_by_field_name("parameters") else {
            continue;
        };
        let params: Vec<_> = params.named_children(&mut params.walk()).collect();
        if let Signature::Fixed {
            parameters,
            result: Some(ty),
            ..
        } = Signature::from_rust(item, &params, raw)
        {
            let fact = if ty == "()" {
                Fact::Unit
            } else if matches!(parameters.as_slice(), [Some(t)] if t == "&str")
                && whole_number(item, &params, raw, &ty).is_some()
            {
                Fact::WholeNumber
            } else {
                continue;
            };
            defs.insert(
                name,
                Some((
                    item.start_position().row + 1,
                    item.end_position().row + 1,
                    fact,
                )),
            );
        }
    }
    defs
}

pub(super) fn check(
    cwd: &Path,
    revision: &str,
    outline: &Outline,
    mut report: impl FnMut(usize, &str, String),
) {
    let mut owners = BTreeMap::new();
    let mut fields = vec![
        (0, "/title", &outline.title),
        (0, "/promise", &outline.promise),
    ];
    let mut row = 0;
    for part in &outline.parts {
        row += 1;
        fields.extend([(row, "/title", &part.title), (row, "/goal", &part.goal)]);
        for chapter in &part.chapters {
            row += 1;
            if let [article] = chapter.articles.as_slice() {
                owners.insert(row, article.source.symbol.as_str());
            }
            fields.extend([
                (row, "/title", &chapter.title),
                (row, "/goal", &chapter.goal),
            ]);
            for article in &chapter.articles {
                row += 1;
                owners.insert(row, article.source.symbol.as_str());
                fields.extend([
                    (row, "/title", &article.title),
                    (row, "/question", &article.question),
                ]);
            }
        }
    }
    let names = outline_articles(outline)
        .map(|a| a.source.symbol.as_str())
        .filter(|s| !s.is_empty())
        .collect::<BTreeSet<_>>();
    let mut requests = BTreeMap::new();
    for (row, field, text) in fields {
        for name in claims(text) {
            requests
                .entry(name)
                .or_insert_with(BTreeSet::new)
                .insert((row, field, Fact::Unit));
        }
        for clause in number_claims(text) {
            let mut cited = names
                .iter()
                .copied()
                .filter(|name| crate::learn_cite::contains_word(clause, name));
            let name = match (cited.next(), cited.next()) {
                (Some(name), None) => Some(name),
                (None, None) => owners.get(&row).copied(),
                // With several names, bind only an explicit subject.
                _ => clause.split_once("如何").and_then(|(left, _)| {
                    let subject = left
                        .trim_end()
                        .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .next()?;
                    names.get(subject).copied()
                }),
            };
            if let Some(name) = name {
                requests
                    .entry(name)
                    .or_default()
                    .insert((row, field, Fact::WholeNumber));
            }
        }
    }
    if requests.is_empty() {
        return;
    }
    let mut by_path = BTreeMap::new();
    for article in outline_articles(outline) {
        for s in std::iter::once(&article.source).chain(
            article
                .supporting_sources
                .iter()
                .take(MAX_SUPPORTING_WINDOWS),
        ) {
            if requests.contains_key(s.symbol.as_str()) && safe_path(&s.path) {
                by_path.entry(&s.path).or_insert_with(Vec::new).push(s);
            }
        }
    }
    let mut ambiguous = HashSet::new();
    let mut facts = BTreeMap::new();
    for (path, sources) in by_path {
        let defs = path
            .ends_with(".rs")
            .then(|| source_text(cwd, revision, path).ok())
            .flatten();
        let lines = defs.as_deref().map(definitions).unwrap_or_default();
        for s in sources {
            let name = s.symbol.as_str();
            let Some(&Some((start, end, fact))) = lines.get(name) else {
                ambiguous.insert(name);
                continue;
            };
            if s.start < start
                || s.end > end
                || facts
                    .insert(name, (path, start, fact))
                    .is_some_and(|prev| prev != (path, start, fact))
            {
                ambiguous.insert(name);
            }
        }
    }
    for (name, (path, line, fact)) in facts {
        if ambiguous.contains(name) {
            continue;
        }
        for &(row, field, expected) in &requests[name] {
            if fact != expected {
                continue;
            }
            let why = match fact {
                Fact::Unit => "返回单元类型 ()，请区分它自身的返回值与它观察的其他函数的结果",
                Fact::WholeNumber => "仅对整段字符串调用整数解析方法并在失败时使用默认值，函数体中没有自调用、循环或分隔计数。请同步核对标题和学习目标",
            };
            report(
                row,
                field,
                format!("记录 {row} 的 {field} 与 {path}:{line} 冲突。{name} {why}"),
            );
        }
    }
}

pub(super) fn validate_saved(cwd: &Path, book: &Book) -> Result<(), String> {
    let mut errors = Vec::new();
    check(cwd, &book.revision, &book.outline, |_, _, msg| {
        errors.push(msg)
    });
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("已保存大纲需要修订。{}", errors.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_direct_integer_conversion_proves_whole_input() {
        let defs = definitions(
            r#"
fn parse(s: &str) -> i16 { s.parse().unwrap_or(7) }
fn convert(s: &str) -> u64 { s.parse::<u64>().unwrap_or(1) }
fn nested(s: &str) -> u32 { nested(s.trim()) }
fn changed(s: &str) -> u32 { s.trim().parse().unwrap_or(0) }
fn custom(s: Input) -> u32 { s.parse().unwrap_or(0) }
fn indirect(s: &str) -> u32 { s.parse().unwrap_or(indirect(s)) }
fn mixed(s: &str) -> u32 { for _ in s.lines() {} s.parse().unwrap_or(0) }
"#,
        );
        for name in ["parse", "convert"] {
            assert_eq!(defs[name].unwrap().2, Fact::WholeNumber);
        }
        for name in ["nested", "changed", "custom", "indirect", "mixed"] {
            assert_eq!(defs[name], None, "{name}");
        }
    }

    #[test]
    fn check_the_entire_ancestry_against_a_pinned_method_call() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        git(cwd, &["init", "-q"]).unwrap();
        let path = cwd.join("lib.rs");
        std::fs::write(
            &path,
            "fn run() {}\nfn decode(t: &str) -> usize { t.parse().unwrap_or(3) }",
        )
        .unwrap();
        git(cwd, &["add", "lib.rs"]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        std::fs::write(&path, "fn decode(t: &str) -> usize { decode(t) }").unwrap();
        let mut outline: Outline = serde_json::from_value(json!({
            "title":"数据流","promise":"从 run 跟到 decode 如何递归统计条目","parts":[{
            "title":"入口","goal":"说明 decode 如何循环计数","chapters":[
                {"key":"first","title":"入口","goal":"调用 run","articles":[{"key":"start","title":"入口函数","question":"调用谁","source":{"path":"lib.rs","symbol":"run","start":1,"end":1}}]},
                {"key":"read","title":"decode：循环与递归计数","goal":"理解逗号分隔文本如何被解析成条目数",
                "articles":[{"key":"convert","title":"分隔文本如何变成计数","question":"如何解析整数",
                "source":{"path":"lib.rs","symbol":"decode","start":2,"end":2}}]}
            ]}]
        })).unwrap();
        let errors = |outline: &Outline| {
            let mut rows = vec![];
            check(cwd, rev.trim(), outline, |row, field, msg| {
                assert!(msg.contains("lib.rs:2"), "{msg}");
                rows.push(format!("{row}{field}"));
            });
            rows
        };
        assert_eq!(
            errors(&outline),
            ["0/promise", "1/goal", "4/goal", "4/title", "5/title"]
        );
        outline.promise = "递归调用 run，随后用 decode 解析整数".into();
        outline.parts[0].goal = "比较解码成功与失败".into();
        let chapter = &mut outline.parts[0].chapters[1];
        chapter.title = "为何不是自递归".into();
        chapter.goal = "输入逗号分隔文本时观察解析失败".into();
        chapter.articles[0].title = "decode 是否递归调用自己".into();
        assert!(errors(&outline).is_empty());
    }

    #[test]
    fn only_a_unique_synchronous_definition_proves_unit() {
        let defs = definitions("fn duplicate() -> bool { true }\nfn duplicate() {}\nasync fn task() {}\n#[macro_attr]\nfn generated() {}\nfn explicit() -> () {}");
        for name in ["duplicate", "task", "generated"] {
            assert_eq!(defs[name], None);
        }
        assert_eq!(defs["explicit"], Some((6, 6, Fact::Unit)));
    }

    #[test]
    fn scoped_rejection_uses_the_same_pinned_evidence_as_export() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        git(cwd, &["init", "-q"]).unwrap();
        let path = cwd.join("lib.rs");
        std::fs::write(
            &path,
            "fn accepts() -> bool { true }\n#[test]\nfn verify() { assert!(accepts()); }\n",
        )
        .unwrap();
        git(cwd, &["add", "lib.rs"]).unwrap();
        let tree = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        std::fs::write(&path, "fn verify() -> bool { true }").unwrap();
        let survey: Survey = serde_json::from_value(json!({
            "revision":tree.trim(),"format":"md","topic":"程序","files":{"lib.rs":{}}
        }))
        .unwrap();
        let mut book: Book = serde_json::from_value(json!({
            "schema_version":SCHEMA,"revision":tree.trim(),"format":"md",
            "outline":{"title":"运行检查","promise":"追踪调用","parts":[{"title":"检查结果",
               "goal":"观察 accepts 以及 verify 的返回值怎样随之变化",
               "chapters":[{"key":"checks","title":"检查结果","goal":"观察 accepts 的返回值怎样变化",
               "articles":[{"key":"first","title":"检查入口","question":"条件是什么",
                "source":{"path":"lib.rs","symbol":"accepts","start":1,"end":1}},
                {"key":"second","title":"验证条件","question":"如何断言结果",
                "source":{"path":"lib.rs","symbol":"verify","start":3,"end":3}}]}]}]}
        })).unwrap();
        let failure = validate_outline_structure(
            cwd,
            &survey,
            &mut book.outline,
            &EvidenceInventory::default(),
            &mut CheckedCitations::default(),
        )
        .unwrap_err();
        assert_eq!(failure.issues.len(), 1, "{failure:?}");
        assert_eq!(failure.issues[0].path, "/records/1/goal");
        assert!(validate_saved(cwd, &book).unwrap_err().contains("lib.rs:3"));
        for text in [
            "观察 verify 与 accepts 的取值关系",
            "核对 accepts 和 verify 的布尔返回值",
        ] {
            book.outline.parts[0].goal = text.into();
            assert!(validate_saved(cwd, &book).unwrap_err().contains("lib.rs:3"));
        }
        book.outline.parts[0].goal = "verify 通过断言检查 accepts 的返回值怎样变化".into();
        validate_saved(cwd, &book).unwrap();
        book.outline.parts[0].chapters[0].goal = "观察 `verify()` 返回 true".into();
        book.outline.parts[0].chapters[0].articles[1].question =
            "verify 返回的布尔结果是否与 accepts 的返回值一致？".into();
        let mut rows = vec![];
        check(cwd, tree.trim(), &book.outline, |row, field, _| {
            rows.push((row, field.to_owned()))
        });
        assert_eq!(rows, [(2, "/goal".to_owned()), (4, "/question".to_owned())]);
    }

    #[test]
    fn do_not_assert_a_negation_or_hypothesis() {
        for text in [
            "不能说 verify 返回 true",
            "如果 verify 返回 false",
            "verify 检查 accepts 的返回值",
            "verify 的返回值不会变化",
            "观察 verify 的返回值是否变化",
            "观察 verify 的返回值如何保持不变",
            "verify 返回 true 吗",
            "verify 返回 true 吗？",
            "观察 verify 的返回值如何随输入保持不发生变化",
        ] {
            assert_eq!(claims(text).next(), None, "{text}");
        }
    }
}
