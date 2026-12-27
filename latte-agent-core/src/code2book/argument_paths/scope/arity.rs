//! Check complete Rust calls against direct, resolved edges of this excerpt.
//! A comma inside a string, tuple or nested expression is not an argument separator.
use super::*;

fn arguments(
    parser: &mut tree_sitter::Parser,
    tail: &str,
    m: &Material,
) -> Option<(Vec<Option<String>>, usize)> {
    // Limit parsing of malformed examples embedded in prose. Only accept
    // a single complete call, not a prefix recovered by the parser.
    for (end, _) in tail.match_indices(')').take(12) {
        if end > 512 {
            break;
        }
        let code = format!("fn sample() {{ f{}; }}", &tail[..=end]);
        let tree = parser.parse(&code, None)?;
        let root = tree.root_node();
        if root.has_error() {
            continue;
        }
        let body = root.named_child(0)?.child_by_field_name("body")?;
        if body.named_child_count() != 1 {
            return None;
        }
        let call = body.named_child(0)?.named_child(0)?;
        if call.kind() != "call_expression" {
            return None;
        }
        let args = call.child_by_field_name("arguments")?;
        if args.end_byte() != code.len() - 3 {
            return None;
        }
        let args = children(args)?;
        if args.iter().any(|a| a.kind() == "attribute_item") {
            return None;
        }
        return Some((
            args.into_iter()
                .map(|n| signature::rust_value(n, &code, &m.call_signatures))
                .collect(),
            end + 1,
        ));
    }
    None
}

fn counterexample(context: &str) -> bool {
    static ERROR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?:无法|不能|未能|能否)(?:通过)?编译|通不过编译|编译(?:不(?:通过|过|成功)|失败|报错|错误)|能通过编译吗|E0061|E0308",
        )
        .unwrap()
    });
    ERROR.find_iter(context).any(|hit| {
        let prefix = context[..hit.start()].trim_end();
        ![
            "不会",
            "不会出现",
            "不会导致",
            "不会产生",
            "没有",
            "并非",
            "不是",
            "避免",
            "并不",
        ]
        .iter()
        .any(|s| prefix.ends_with(s))
    })
}

pub(in crate::code2book) fn signature_conflict(m: &Material, text: &str) -> Option<String> {
    if let Some(reason) = signature::output_conflict(m, text) {
        return Some(reason);
    }
    if m.call_signatures.is_empty() || !text.contains('(') {
        return None;
    }
    static CALL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[a-zA-Z_][a-zA-Z_0-9]*(?:::[a-zA-Z_][a-zA-Z_0-9]*)*\s*\(").unwrap()
    });
    let mut parser = symbols::parser_for("rust").ok()?;
    for sentence in text.split(['。', '！', '？', '\n', '；']) {
        for hit in CALL.find_iter(sentence) {
            let name = hit.as_str().trim_end_matches('(').trim_end();
            let Some(signature) = m.call_signatures.get(name) else {
                continue;
            };
            let before = sentence[..hit.start()].trim_end();
            if before.ends_with('.') || before.ends_with("::") || before.ends_with("fn") {
                continue;
            }
            let tail = &sentence[hit.end() - 1..];
            let Some((actual, len)) = arguments(&mut parser, tail, m) else {
                continue;
            };
            let Some(reason) = signature.mismatch(name, &actual) else {
                continue;
            };
            // Look outside the argument list. A quoted string or another
            // example in the same sentence cannot excuse this call.
            let after = &tail[len..];
            let after = &after[..CALL.find(after).map_or(after.len(), |next| next.start())];
            let prefix = before
                .rsplit(['，', ',', '）', ')'])
                .next()
                .unwrap_or_default();
            if counterexample(prefix) || counterexample(after) {
                continue;
            }
            return Some(format!(
                "{reason}。请按定义修正调用，或明确说明该反例无法编译"
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn material() -> Material {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.call_signatures = BTreeMap::from([
            ("store::open".into(), Signature::Arity(0)),
            ("parse".into(), Signature::Arity(2)),
        ]);
        m
    }

    #[test]
    fn count_syntax_arguments_and_respect_qualifiers() {
        let m = material();
        for ok in [
            "store::open() 后调用 parse((1, 2), nested(3, 4))。",
            r#"parse("a,b", [1, 2],)"#,
            "other::parse(1) 与 obj.parse() 和 open(1)",
            "store::open(1) 会导致编译错误。",
            "多传一个参数，例如 store::open(1) 会直接编译不过。",
            "改为 store::open(1) 通不过编译。",
            "store::open(1) 能否编译？",
            "parse(...)",
        ] {
            assert_eq!(signature_conflict(&m, ok), None, "{ok}");
        }
        for bad in [
            "把调用改成 store::open(1)，入口不变。",
            "parse(1)",
            "parse((1,2))",
            "store::open(nested(3,4))",
            "parse(1,2,3)",
            "store::open(1) 不会出现编译错误。",
            "store::open(1) 正常，通过 parse(1) 则会编译失败。",
            r#"store::open("编译错误")"#,
        ] {
            assert!(signature_conflict(&m, bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn reject_only_the_affected_field_including_self_check() {
        let m = material();
        let vars = article_repair::tests::fixture();
        for field in [
            "self_check",
            "answer",
            "explanation",
            "introduction",
            "recap",
            "example_reason",
            "example_input",
            "example_result",
        ] {
            let mut draft: Value = decode(&vars["article_draft"]).unwrap();
            draft[field] = json!("把调用改成 store::open(1)，运行时会多传一个数据。");
            let draft: Draft = serde_json::from_value(draft).unwrap();
            let failure = article_contract::check_submission(&draft, &m)
                .err()
                .unwrap();
            assert!(failure.only_field(field), "{field}");
        }
    }

    #[test]
    fn collect_only_fixed_direct_signatures() {
        let raw = "fn run(){send(1,2); conditional();}\nfn send(x:i32, y:i32){inner();}\nfn inner(){}\nfn conditional(#[cfg(unix)] n:i32){}";
        let root = Source {
            path: "lib.rs".into(),
            symbol: "run".into(),
            start: 1,
            end: 1,
            definition: None,
        };
        let mut arities = BTreeMap::new();
        reachable(
            Path::new("."),
            "",
            &root,
            raw,
            std::iter::empty(),
            &mut arities,
        )
        .unwrap();
        assert_eq!(
            json!(arities),
            json!({"send":{"parameters":["i32","i32"],"result":"()"}})
        );
    }
}

#[cfg(test)]
mod typed_tests {
    use super::*;

    fn fixture() -> Material {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        let raw = r#"fn run(){let n=parse("42");show(allowed(n,true)); send('a',1.0); wrap(n); later();}
fn parse(text: &str) -> u32 { 42 }
fn allowed(count: u32, enabled: bool) -> bool { enabled && count>10 }
fn show(ready: bool) { println!("{ready}"); }
fn send(c: char, value: f32) {}
fn wrap<T>(value: T) {}
async fn later() -> bool { true }"#;
        let root = Source {
            path: "lib.rs".into(),
            symbol: "run".into(),
            start: 1,
            end: 1,
            definition: None,
        };
        reachable(
            Path::new("."),
            "",
            &root,
            raw,
            std::iter::empty(),
            &mut m.call_signatures,
        )
        .unwrap();
        m
    }

    #[test]
    fn reject_numeric_output_only_for_direct_boolean_display() {
        let m = fixture();
        for bad in [
            "show 打印 42。",
            "show 打印 ready 的值 1 并换行。",
            "终端打印一行 42，由 show 产生。",
        ] {
            assert!(signature_conflict(&m, bad).is_some(), "{bad}");
        }
        for ok in [
            "show 不会打印 42。",
            "show 打印 true。",
            "parse 输出 42，show 打印布尔值。",
            "另一个函数输出 42。",
        ] {
            assert_eq!(signature_conflict(&m, ok), None, "{ok}");
        }
    }

    #[test]
    fn only_diagnose_proven_type_mismatches() {
        let m = fixture();
        for ok in [
            r#"allowed(parse("42"), true)"#,
            "allowed(0xff32, false)",
            "allowed(n, ready)",
            "allowed(n as u32, !ready)",
            "show(allowed(42,true))",
            "send('a', 1.0)",
            "wrap(false)",
            "show(later())",
            "show(1) 会导致 E0308。",
        ] {
            assert_eq!(signature_conflict(&m, ok), None, "{ok}");
        }
        for (bad, expected) in [
            ("allowed(1, 0)", "第 2 个参数要求 bool"),
            ("allowed(1i32, true)", "要求 u32"),
            ("parse(42)", "要求 &str"),
            (r#"show(parse("42"))"#, "这里传入的是 u32"),
            ("show(send('x', 1.0))", "这里传入的是 ()"),
            ("send(1, 2.0)", "要求 char"),
            ("send('a', 2.0f64)", "要求 f32"),
            ("allowed(1.0, true)", "要求 u32"),
            (r#"show("false")"#, "要求 bool"),
        ] {
            let reason = signature_conflict(&m, bad).unwrap_or_else(|| panic!("{bad}"));
            assert!(reason.contains(expected), "{bad} {reason}");
        }
    }

    #[test]
    fn check_typed_calls_in_drafts_and_keep_legacy_checkpoints_readable() {
        let m = fixture();
        let vars = article_repair::tests::fixture();
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        draft.self_check = "将调用改成 allowed(42, 1) 能得到什么结果？".into();
        assert!(
            article_contract::check_submission(&draft, &m)
                .unwrap_err()
                .only_field("self_check")
        );
        let mut payload: Value = decode(&vars["material"]).unwrap();
        let local = article_batches::local_material(&payload);
        payload["call_signatures"] = json!(m.call_signatures);
        assert_eq!(article_batches::local_material(&payload), local);
        let fresh: Material = serde_json::from_value(payload.clone()).unwrap();
        assert!(signature_conflict(&fresh, "allowed(42, 1)").is_some());
        payload.as_object_mut().unwrap().remove("call_signatures");
        payload["rust_call_arities"] = json!({"allowed":2});
        let old: Material = serde_json::from_value(payload).unwrap();
        assert!(signature_conflict(&old, "allowed(42, 1)").is_none());
        assert!(signature_conflict(&old, "allowed(42)").is_some());
    }
}
