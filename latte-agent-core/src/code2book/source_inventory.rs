//! A bounded list of observations from the pinned source. A source location
//! is evidence of syntax, never a claim that the statement always runs.
use super::*;
pub(super) mod claims;
pub(super) mod priority;
use tree_sitter::Node;

const LIMIT: usize = 24;

#[derive(Default)]
struct List {
    rows: Vec<Value>,
    omitted: usize,
    spans: Vec<(usize, std::ops::Range<usize>)>,
}
impl List {
    fn push(&mut self, kind: &str, path: &str, line: usize, code: &str, note: &str) {
        let code = code.trim();
        if code.is_empty() {
            return;
        }
        if self.rows.len() >= LIMIT || code.chars().count() > 280 || note.chars().count() > 300 {
            self.omitted += 1;
            return;
        }
        let at = format!("{path}:{line}");
        let id = publication::sha256(format!("{kind}\0{at}\0{code}").as_bytes());
        if self.rows.iter().any(|r| r["id"] == id[..16]) {
            return;
        }
        self.rows
            .push(json!({"id":&id[..16],"kind":kind,"at":at,"code":code,"note":note}));
    }

    // Only group calls whose syntax lies inside a retained statement. In
    // particular, a call in an if body is not part of the guard.
    fn containers(&self) -> Containers {
        let mut result = Containers::new();
        for (i, call) in &self.spans {
            if self.rows[*i]["kind"] != "调用" {
                continue;
            }
            if let Some((j, _)) = self
                .spans
                .iter()
                .filter(|(j, outer)| {
                    matches!(
                        self.rows[*j]["kind"].as_str(),
                        Some("判断" | "返回" | "写入")
                    ) && outer.start <= call.start
                        && outer.end >= call.end
                })
                .min_by_key(|(_, outer)| outer.len())
            {
                result.insert(
                    self.rows[*i]["id"].as_str().unwrap().to_owned(),
                    self.rows[*j]["id"].as_str().unwrap().to_owned(),
                );
            }
        }
        result
    }

    fn walk(&mut self, n: Node<'_>, src: &Source, raw: &str, known: &BTreeSet<(usize, &str)>) {
        let line = n.start_position().row + 1;
        if line > src.end || n.end_position().row + 1 < src.start || n.is_error() || n.is_missing()
        {
            return;
        }
        if matches!(
            n.kind(),
            "lambda_expression"
                | "function_definition"
                | "class_specifier"
                | "preproc_def"
                | "preproc_function_def"
        ) {
            return;
        }
        let observation = match n.kind() {
            "if_statement" | "while_statement" | "for_statement" | "conditional_expression" => {
                n.child_by_field_name("condition").map(|c| {
                    (
                        "判断",
                        c,
                        "核对整个条件及短路顺序，单个子条件不能代表最终结果。",
                    )
                })
            }
            "goto_statement" if n.child_by_field_name("label").is_some() => Some((
                "跳转",
                n,
                "执行到此处才跳到指定标签。这里只证明跳转目标，标签后的处理需另查源码。",
            )),
            "return_statement" if !known.contains(&(line, "返回")) => {
                Some(("返回", n, "只有执行到这条语句，才按此处的表达式返回。"))
            }
            "assignment_expression" | "update_expression" if !known.contains(&(line, "写入")) => {
                Some((
                    "写入",
                    n,
                    "核对写入位置和执行条件，不能据此推断其他路径也会写入。",
                ))
            }
            "call_expression"
                if !known.contains(&(line, "传参与返回"))
                    && !n
                        .child_by_field_name("function")
                        .is_some_and(|f| f.kind() == "primitive_type") =>
            {
                Some((
                    "调用",
                    n,
                    "按位置核对实参，调用点不能证明被调函数内部的副作用。",
                ))
            }
            "parameter_list"
                if !known.contains(&(line, "形参"))
                    && n.parent()
                        .is_some_and(|p| p.kind() == "function_declarator") =>
            {
                Some(("形参", n, "声明形参，不表示已经调用。"))
            }
            _ => None,
        };
        if let Some((kind, node, note)) = observation {
            let start = node.start_position().row + 1;
            if start >= src.start && node.end_position().row < src.end && !node.has_error() {
                let mut detail = note.to_owned();
                if matches!(kind, "写入" | "返回" | "调用" | "跳转") {
                    let mut child = node;
                    while let Some(parent) = child.parent() {
                        if parent.kind() == "if_statement" {
                            let arm = if parent.child_by_field_name("consequence") == Some(child) {
                                Some("成立")
                            } else if parent.child_by_field_name("alternative") == Some(child) {
                                Some("不成立")
                            } else {
                                None
                            };
                            if let Some(arm) = arm {
                                let guard = parent.start_position().row + 1;
                                if guard >= src.start {
                                    detail = format!("位于第 {guard} 行判断{arm}的分支。{note}");
                                }
                                break;
                            }
                        }
                        child = parent;
                    }
                }
                let index = self.rows.len();
                self.push(kind, &src.path, start, &raw[node.byte_range()], &detail);
                if self.rows.len() > index {
                    self.spans.push((index, node.byte_range()));
                }
            }
        }
        let mut cursor = n.walk();
        for child in n.named_children(&mut cursor) {
            self.walk(child, src, raw, known)
        }
    }
}

type Containers = std::collections::BTreeMap<String, String>;
pub(super) fn build(cwd: &Path, m: &Material, src: &Source) -> (Value, Containers) {
    use local_facts::Fact::*;
    let mut list = List::default();
    let mut known = BTreeSet::new();
    for (&line, f) in &m.local_facts {
        let kind = match f {
            Parameters { .. } => "形参",
            CallbackReturn { .. } => "传参与返回",
            FlagWrite { .. } | Assignment { .. } => "写入",
            Declaration { .. } => "声明",
            ResultType { .. } => "返回类型",
            _ => "返回",
        };
        if let Some(code) = line.checked_sub(m.start_line).and_then(|i| m.code.get(i)) {
            list.push(kind, &m.source_path, line, code, &f.note());
            known.insert((line, kind));
            known.insert((
                line,
                if kind == "传参与返回" {
                    "返回"
                } else {
                    kind
                },
            ));
        }
    }
    call_diagram::inventory(m, |kind, path, line, code, note| {
        list.push(kind, path, line, code, note)
    });
    let mut parsed = false;
    if let Ok(raw) = pinned_source_text(cwd, &m.revision, &src.path, MAX_TARGET_SOURCE_BYTES) {
        if let Some((sites, tree)) = shared_statements::parse(&src.path, &raw) {
            if let Some(function) = defining_site(&sites, src).and_then(|s| s.syntax_node(&tree)) {
                if let Some(code) = review_evidence::executable_lines(&src.path, &raw)
                    .filter(|s| s.len() == raw.len())
                {
                    let mut cursor = function.walk();
                    for child in function.named_children(&mut cursor) {
                        list.walk(child, src, &code, &known);
                    }
                    parsed = true;
                }
            }
        }
    }
    // The pinned revision belongs to the outer article payload. Keep it out of
    // this content projection so unrelated commits do not defeat migration.
    let containers = list.containers();
    list.rows.sort_by_key(|r| {
        r["at"]
            .as_str()
            .and_then(|s| s.rsplit_once(':'))
            .map(|(path, n)| (path != src.path, n.parse::<usize>().unwrap_or_default()))
            .unwrap_or_default()
    });
    (
        json!({"rows":list.rows,"omitted":list.omitted,"parsed":parsed}),
        containers,
    )
}

// A lexical index only. An identifier match is not a semantic verdict.
pub(super) fn mentions(list: &Value, draft: &Value) -> Value {
    let fields = [
        "introduction",
        "example_input",
        "example_reason",
        "example_result",
        "explanation",
        "recap",
        "self_check",
        "answer",
    ];
    let terms = fields.map(|f| (f, planning::tokens(draft[f].as_str().unwrap_or_default())));
    let mut result = json!({});
    for row in list["rows"].as_array().into_iter().flatten() {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        let tokens = planning::tokens(row["code"].as_str().unwrap_or_default());
        for (field, words) in &terms {
            let matched: Vec<_> = tokens
                .intersection(words)
                .copied()
                .filter(|s| {
                    s.len() >= 3
                        && !matches!(
                            *s,
                            "void"
                                | "int"
                                | "char"
                                | "unsigned"
                                | "static"
                                | "const"
                                | "return"
                                | "else"
                                | "struct"
                                | "bool"
                                | "long"
                                | "size_t"
                        )
                        && !s.starts_with(|c: char| c.is_ascii_digit())
                })
                .take(6)
                .collect();
            if !matched.is_empty() {
                result[id][*field] = json!(matched);
            }
        }
    }
    result
}

pub(super) fn view(
    cwd: &Path,
    id: &str,
    ch: &str,
    key: &str,
    revision: &str,
) -> Result<Value, String> {
    let _lock = publication::lock(cwd, id)?;
    Ok(locked(cwd, id, ch, key, revision)?.0)
}

fn locked(
    cwd: &Path,
    id: &str,
    ch: &str,
    key: &str,
    revision: &str,
) -> Result<(Value, Option<claims::Context>), String> {
    let book = snapshot(cwd, id)?;
    if book.revision != revision {
        return Err("源码版本已变化，请刷新目录".into());
    }
    let reference = format!("{id}/{ch}/{key}");
    let article = chapters(&book)
        .find(|c| c.key == ch)
        .and_then(|c| c.articles.iter().find(|a| a.key == key))
        .ok_or("目录缺少本篇")?;
    let src = &article.source;
    let m = material(cwd, &reference, &book)?;
    let (mut data, containers) = build(cwd, &m, src);
    let digest = publication::sha256(compact(&data)?.as_bytes());
    priority::assign(&book, article, &mut data, &containers);
    let ranked_digest = publication::sha256(compact(&data)?.as_bytes());
    data["revision"] = json!(book.revision);
    if let Some(raw) = publication::read_regular(cwd, &published_draft(id, ch, key))? {
        let (board, _) = board_context::projection(cwd, &format!("docs/books/{id}/OUTLINE.md"))?;
        let current = board["articles"].as_array().into_iter().flatten().any(|a| {
            a["reference"] == reference
                && (a["teaching"]["reading_snapshot"].is_string()
                    || a["teaching"]["blind_read"].is_object())
        });
        let verified = reader::supplement::snapshot(cwd, id, ch, key, &raw);
        if !current || verified.is_err() {
            data["stale"] = json!(true);
            return Ok((data, None));
        }
        let draft: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        data["supplied"] = json!(
            draft["_blocks"]["teaching"]["inventory_hash"] == digest
                || draft["_blocks"]["teaching"]["inventory_hash"] == ranked_digest
        );
        let hits = mentions(&data, &draft);
        for r in data["rows"].as_array_mut().unwrap() {
            r["mentions"] = hits[r["id"].as_str().unwrap()].clone();
            let at = r["at"].as_str().unwrap();
            if let Some((path, line)) = at.rsplit_once(':') {
                if path == src.path && draft["notes"][line].is_string() {
                    r["annotation"] = draft["notes"][line].clone();
                }
            }
        }
        let ctx = claims::Context::new(cwd, id, ch, key, &book, &draft, &data, &verified?.0)?;
        ctx.attach(&mut data)?;
        return Ok((data, Some(ctx)));
    }
    Ok((data, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rows(raw: &str, start: usize, end: usize) -> Vec<Value> {
        parsed_list(raw, start, end).rows
    }

    #[test]
    fn only_calls_in_retained_expressions_share_a_teaching_point() {
        let raw = "int pick(int x) {
 if (check(
 x)) log(x);
 return f(x);
}";
        let list = parsed_list(raw, 1, 5);
        let groups = list.containers();
        let kind = |r: &Value| {
            groups.get(r["id"].as_str().unwrap()).map(|id| {
                list.rows.iter().find(|p| p["id"] == *id).unwrap()["kind"]
                    .as_str()
                    .unwrap()
            })
        };
        let parents: Vec<_> = list
            .rows
            .iter()
            .filter(|r| r["kind"] == "调用")
            .map(kind)
            .collect();
        assert_eq!(parents, [Some("判断"), None, Some("返回")]);
        assert!(parsed_list(raw, 2, 2).containers().is_empty());
    }
    fn parsed_list(raw: &str, start: usize, end: usize) -> List {
        let src = Source {
            symbol: "pick".into(),
            path: "pick.c".into(),
            start,
            end,
            definition: None,
        };
        let (sites, tree) = shared_statements::parse(&src.path, raw).unwrap();
        let function = defining_site(&sites, &src)
            .unwrap()
            .syntax_node(&tree)
            .unwrap();
        let code = review_evidence::executable_lines(&src.path, raw).unwrap();
        let mut list = List::default();
        for child in function.named_children(&mut function.walk()) {
            list.walk(child, &src, &code, &BTreeSet::new());
        }
        list
    }

    #[test]
    fn guarded_goto_proves_a_destination_without_claiming_its_outcome() {
        let raw = "int pick(int x) {\n if (bad(x)) {\n  goto label_oom;\n }\n return 0;\nlabel_oom: return -1;\n}";
        let all = rows(raw, 2, 4);
        let jump = all.iter().find(|r| r["kind"] == "跳转").unwrap();
        assert_eq!(jump["code"], "goto label_oom;");
        let note = jump["note"].as_str().unwrap();
        assert!(note.contains("第 2 行判断成立") && note.contains("另查源码"));
        assert!(!all.iter().any(|r| r["kind"] == "返回"));
        let isolated = rows(raw, 3, 3);
        assert_eq!(isolated[0]["id"], jump["id"]);
        assert!(!isolated[0]["note"].as_str().unwrap().contains("第 2 行"));
    }

    #[test]
    fn keeps_guards_writes_and_calls_in_scope() {
        let raw = "int pick(int x) {\n if (x && ok(x)) { /* return bad(); */\n  x = f(x);\n }\n return x;\n}";
        let all = rows(raw, 1, 6);
        for kind in ["形参", "判断", "写入", "返回", "调用"] {
            assert!(all.iter().any(|r| r["kind"] == kind), "{kind} {all:?}");
        }
        assert!(!json!(all).to_string().contains("bad"));
        let slice = rows(raw, 3, 3);
        assert_eq!(slice.len(), 2);
        assert!(all.iter().any(
            |r| r["kind"] == "写入" && r["note"].as_str().unwrap().contains("第 2 行判断成立")
        ));
        // The same statement keeps its identity. The smaller citation must
        // not present an out-of-scope condition as available evidence.
        for r in &slice {
            assert_eq!(r["at"], "pick.c:3");
            assert!(
                all.iter().any(|a| a["id"] == r["id"]
                    && a["code"] == r["code"]
                    && a["kind"] == r["kind"])
            );
            assert!(!r["note"].as_str().unwrap().contains("第 2 行"));
        }
        assert_ne!(slice[0]["id"], slice[1]["id"]);
    }

    #[test]
    fn index_uses_whole_identifiers_only() {
        let facts = json!({"rows":[{"id":"x","code":"return pick(value);"}]});
        let draft = json!({"explanation":"执行 pick，传入 value。","answer":"return pick_other 最终返回。"});
        assert_eq!(
            mentions(&facts, &draft),
            json!({"x":{"explanation":["pick","value"]}})
        );
    }

    #[test]
    fn bounded_without_cutting_expressions() {
        let mut list = List::default();
        for i in 1..=LIMIT + 3 {
            list.push("返回", "f.c", i, "return x;", "核对");
        }
        assert_eq!(list.rows.len(), LIMIT);
        assert_eq!(list.omitted, 3);
    }
}

// Called under the publication lock. Resolve the citation from the stored
// assessment instead of accepting a paragraph, verdict or quote from the UI.
pub(super) fn repair_source(
    cwd: &Path,
    id: &str,
    ch: &str,
    key: &str,
    fact: &str,
    token: Option<&str>,
) -> Result<(Value, Value), String> {
    let revision = snapshot(cwd, id)?.revision;
    let (data, _) = locked(cwd, id, ch, key, &revision)?;
    if token.is_some_and(|t| data["claim_snapshot"] != t) {
        return Err("正文核验记录已变化，请重新提取".into());
    }
    let row = data["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["id"] == fact)
        .ok_or("未找到源码事实")?;
    let finding = &row["claim"]["finding"];
    let field = match finding["label"].as_str() {
        Some("missing") if row["priority"]["level"] == "core" => "explanation",
        Some("wrong" | "unsupported") => finding["field"].as_str().ok_or("缺少引用位置")?,
        Some("explained") if row["claim"]["disagreement"].is_string() => {
            finding["field"].as_str().ok_or("缺少争议位置")?
        }
        _ => return Err("仅支持有引文的错误、越界或争议，以及核心遗漏".into()),
    };
    Ok((
        json!({"id":fact,"field":field,"at":row["at"],"code":row["code"],"note":row["note"],"claim":row["claim"]}),
        row["priority"].clone(),
    ))
}
