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

fn unit_lines(raw: &str) -> BTreeMap<&str, Option<(usize, usize)>> {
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
            result: Some(ty), ..
        } = Signature::from_rust(item, &params, raw)
        {
            if ty == "()" {
                defs.insert(
                    name,
                    Some((item.start_position().row + 1, item.end_position().row + 1)),
                );
            }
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
            fields.extend([
                (row, "/title", &chapter.title),
                (row, "/goal", &chapter.goal),
            ]);
            for article in &chapter.articles {
                row += 1;
                fields.extend([
                    (row, "/title", &article.title),
                    (row, "/question", &article.question),
                ]);
            }
        }
    }
    let mut requests = BTreeMap::new();
    for (row, field, text) in fields {
        for name in claims(text) {
            requests
                .entry(name)
                .or_insert_with(BTreeSet::new)
                .insert((row, field));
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
        let lines = defs.as_deref().map(unit_lines).unwrap_or_default();
        for s in sources {
            let name = s.symbol.as_str();
            let Some(&Some((start, end))) = lines.get(name) else {
                ambiguous.insert(name);
                continue;
            };
            if s.start < start
                || s.end > end
                || facts
                    .insert(name, (path, start))
                    .is_some_and(|prev| prev != (path, start))
            {
                ambiguous.insert(name);
            }
        }
    }
    for (name, (path, line)) in facts {
        if ambiguous.contains(name) {
            continue;
        }
        for &(row, field) in &requests[name] {
            report(row,field,format!("记录 {row} 的 {field} 与 {path}:{line} 冲突。{name} 返回单元类型 ()，请区分它自身的返回值与它观察的其他函数的结果"));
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
    fn only_a_unique_synchronous_definition_proves_unit() {
        let defs = unit_lines("fn duplicate() -> bool { true }\nfn duplicate() {}\nasync fn task() {}\n#[macro_attr]\nfn generated() {}\nfn explicit() -> () {}");
        for name in ["duplicate", "task", "generated"] {
            assert_eq!(defs[name], None);
        }
        assert_eq!(defs["explicit"], Some((6, 6)));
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
