//! Only draw paths backed by the pinned call, its formal parameter and
//! actual return statements. The graph describes alternatives, not a trace.
use super::*;
pub(crate) mod points;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Routes {
    path: String,
    pub(super) parameter: String,
    next: Option<String>,
    direct: usize,
    delegated: usize,
    direct_source: String,
    delegated_source: String,
}

impl Routes {
    pub(super) fn invocation(&self) -> (usize, &str) {
        (self.delegated, &self.delegated_source)
    }

    // analyze() requires a return through the callback with the callee's
    // first parameter. Keep its actual name, which may differ at the call site.
    pub(super) fn callback_hint(&self, callback: &str) -> String {
        format!(
            "接收参数并决定是否调用备用函数。{} 接收 &{callback}。若讲到调用 {callback}，按源码 {} 写清实际传入的参数和结果去向。不要猜测是否一定调用。",
            self.parameter, self.delegated_source
        )
    }
}

pub(super) fn inventory(m: &Material, mut add: impl FnMut(&str, &str, usize, &str, &str)) {
    let (Some(r), Some((callee, _, callback))) =
        (&m.callback_routes, local_facts::forwarded_callback(m))
    else {
        return;
    };
    add(
        "直接返回", &r.path, r.direct, &r.direct_source,
        &format!("{callee} 的一处直接返回。不能从调用点断定会走这里。"),
    );
    add(
        "回调返回", &r.path, r.delegated, &r.delegated_source,
        &format!("{callee} 的形参 {} 接收 &{callback}，执行到此处才通过它调用并返回结果。", r.parameter),
    );
}

pub(super) fn resolve(cwd: &Path, book: &Book, m: &Material) -> Option<Routes> {
    let (callee, _, _) = local_facts::forwarded_callback(m)?;
    let mut candidates = outline_articles(&book.outline)
        .map(|a| &a.source)
        .filter(|s| s.symbol == callee);
    let source = candidates.next()?;
    if candidates.any(|s| s.path != source.path) || graph_language(&source.path).ok()? != "c" {
        return None;
    }
    let raw =
        pinned_source_text(cwd, &book.revision, &source.path, MAX_TARGET_SOURCE_BYTES).ok()?;
    let mut routes = analyze(&raw, source)?;
    // A title similarity is not enough. Only a unique writing successor
    // whose pinned excerpt actually covers this call can inherit it.
    if let Some(ctx) = &m.callback_ctx {
        let mut matches = outline_articles(&book.outline).filter(|a| {
            let s = &a.source;
            s.path == source.path
                && s.symbol == callee
                && (s.start..=s.end).contains(&routes.delegated)
                && ctx.targets.contains_key(&a.key)
        });
        if let (Some(a), None) = (matches.next(), matches.next()) {
            routes.next = Some(a.key.clone());
        }
    }
    Some(routes)
}

fn analyze(raw: &str, source: &Source) -> Option<Routes> {
    analyze_returns(raw, source, false).map(|(routes, _)| routes)
}

pub(super) fn analyze_returns(raw: &str, source: &Source, scoped: bool) -> Option<(Routes, usize)> {
    let sites = symbols::index("c", raw).ok()?;
    let site = defining_site(&sites, source)?;
    let tree = source_snapshot::parse("c", raw)?;
    let function = site.syntax_node(&tree)?;
    let params = argument_paths::parameters(function)?;
    let [first, second] = params.as_slice() else {
        return None;
    };
    let arg = first.child_by_field_name("declarator")?;
    if arg.kind() != "identifier" {
        return None;
    }
    let formal_line = second.start_position().row + 1;
    let second = second.child_by_field_name("declarator")?;
    static CALLBACK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^\s*\**\s*\(\s*\*?\s*([A-Za-z_]\w*)\s*\)\s*\(").unwrap()
    });
    let name = CALLBACK
        .captures(&raw[second.byte_range()])?
        .get(1)?
        .as_str();
    let expected = format!("{}({})", name, &raw[arg.byte_range()]);
    let body = function.child_by_field_name("body")?;
    if scoped {
        // A rebind, local shadow or escaped callback makes the link uncertain.
        let mut nodes = vec![body];
        while let Some(n) = nodes.pop() {
            if n.kind() == "identifier" && &raw[n.byte_range()] == name {
                let parent = n.parent()?;
                if parent.kind() != "call_expression" || parent.child_by_field_name("function")? != n {
                    return None;
                }
            }
            nodes.extend(argument_paths::children(n)?);
        }
    }
    let mut pending = vec![body];
    let (mut direct, mut delegated) = (None, None);
    while let Some(node) = pending.pop() {
        match node.kind() {
            "compound_statement" | "if_statement" | "else_clause" => {
                pending.extend(argument_paths::children(node)?)
            }
            "return_statement" => {
                let value = node.named_child(0)?;
                let line = node.start_position().row + 1;
                if value.kind() == "call_expression"
                    && raw[value.byte_range()]
                        .split_whitespace()
                        .collect::<String>()
                        == expected
                {
                    if !scoped || (source.start <= line && node.end_position().row < source.end) {
                        if scoped && delegated.is_some() {
                            return None;
                        }
                        delegated = Some((line, node.byte_range()));
                    }
                } else if value.kind() == "identifier" {
                    direct = Some((line, node.byte_range()));
                }
            }
            _ => {}
        }
    }
    let (direct, first) = direct?;
    let (delegated, second) = delegated?;
    Some((Routes {
        path: source.path.clone(),
        parameter: name.into(),
        next: None,
        direct,
        delegated,
        direct_source: raw[first].to_owned(),
        delegated_source: raw[second].to_owned(),
    }, formal_line))
}

// Do not turn a chapter-wide itinerary into promises in the introduction
// of a single entry-point lesson. Other topics keep the full evidence.
pub(super) fn entry_lesson(m: &Material) -> bool {
    m.callback_routes.is_some()
        && m.coverage
            .as_ref()
            .is_some_and(|c| c.stages == ["entry"] && c.contrast.is_none())
        && m.experiment.is_none()
        && m.reading_plan.is_none()
        && local_facts::forwarded_callback(m).is_some()
}

// These are representative return statements, not a map from every guard
// to its destination. Keep the two citations beside the exact snippets.
pub(super) fn cites_sample_return(m: &Material, text: &str) -> bool {
    if !entry_lesson(m)
        || m.callback_ctx
            .as_ref()
            .is_some_and(|c| !c.incoming.is_empty())
    {
        return false;
    }
    let Some(r) = drawable(m) else { return false };
    static LINE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:(?:^|[^0-9])([0-9]+)\s*行|\bL([0-9]+)\b)").unwrap()
    });
    LINE.captures_iter(text).any(|c| {
        c.get(1)
            .or_else(|| c.get(2))
            .and_then(|v| v.as_str().parse::<usize>().ok())
            .is_some_and(|n| n == r.direct || n == r.delegated)
    })
}

pub(super) fn exercise(m: &Material) -> Option<(String, String)> {
    if !entry_lesson(m) {
        return None;
    }
    let (callee, value, callback) = local_facts::forwarded_callback(m)?;
    Some((
        format!("如果只改变 {value} 的值，传给 {callee} 的两个实参中，哪一个会变？"),
        format!("第一个实参随 {value} 改变。第二个仍是 &{callback}，它指向同一个函数。"),
    ))
}

// Reserve a separate slot only for a successor proven by the pinned
// call and writing DAG. Author-supplied questions still have their own cap.
pub(super) fn successor(m: &Material) -> Option<callback::Followup> {
    if !entry_lesson(m) { return None; }
    let routes = m.callback_routes.as_ref()?;
    let target = routes.next.as_ref()?;
    let line = routes.delegated;
    let (callee, _, callback) = local_facts::forwarded_callback(m)?;
    Some(callback::Followup {
        question: format!("在 {callee} 里，什么条件会让程序走到第 {line} 行，调用 {callback}？"),
        target: Some(target.clone()),
        answer: None,
    })
}

pub(super) fn link_next(m: &Material, d: &mut Draft) {
    let Some(item) = successor(m) else { return };
    if d.followups.iter().any(|q| q.target == item.target || q.question == item.question) {
        return;
    }
    d.followups.push(item);
    if callback::check_body(m, &d.followups, &d.explanation).is_err() {
        d.followups.pop();
    }
}

// Show the exact statement before introducing the vocabulary. The full
// contiguous source and the reviewed line notes remain available below.
pub(super) fn opening(m: &Material) -> Option<(String, String)> {
    if !entry_lesson(m) {
        return None;
    }
    let (&line, _) = m
        .local_facts
        .iter()
        .find(|(_, f)| matches!(f, local_facts::Fact::CallbackReturn { .. }))?;
    let statement = m.code.get(line.checked_sub(m.start_line)?)?.trim();
    if statement.contains('`') || !statement.starts_with("return ") || !statement.ends_with(';') {
        return None;
    }
    let label = format!("{} · 第 {line} 行", m.source_path);
    Some((
        format!("\n`{label}`\n\n````c\n{statement}\n````\n"),
        format!(
            "<small>{}</small><pre><code>{}</code></pre>",
            escape(&label),
            escape(statement)
        ),
    ))
}

pub(super) fn drawable(m: &Material) -> Option<&Routes> {
    let (callee, value, callback) = local_facts::forwarded_callback(m)?;
    let r = m.callback_routes.as_ref()?;
    let entry = &m.symbol;
    if [entry.as_str(), callee, value, callback]
        .iter()
        .any(|s| s.len() > 23 || !identifier(s) || !s.is_ascii())
    {
        return None;
    }
    if callback.len() + value.len() > 24 {
        return None;
    }
    Some(r)
}

pub(super) fn render(m: &Material, md: &mut String, html: &mut String) -> bool {
    let Some((callee, value, callback)) = local_facts::forwarded_callback(m) else {
        return false;
    };
    let Some(r) = drawable(m) else {
        return false;
    };
    let entry = &m.symbol;
    let title = "一次调用，两条返回路径";
    let caption = format!(
        "从 {callee} 出发，一次只沿一条路走。哪条路会通过 {} 调用 {callback}？",
        r.parameter
    );
    let caption = escape(&caption);
    let source = format!(
        "{} · 各举一处返回语句。第 {} 行直接返回，第 {} 行通过函数指针调用。",
        r.path, r.direct, r.delegated
    );
    let _ = write!(
        md,
        r#"
### {title}

```mermaid
flowchart TD
    entry["{entry}"] -->|"{value}, &{callback}"| dispatch["{callee}"]
    dispatch --> direct["直接返回已有结果"]
    dispatch -->|"需要后备处理"| invoke["调用 {callback}"]
    direct --> result["{entry} 将结果交回调用方"]
    invoke --> result
    classDef normal fill:#e7f6f0,stroke:#16745f,color:#103a31
    classDef fallback fill:#fff3dd,stroke:#b67418,color:#6b400c
    class direct normal
    class invoke fallback
```

{caption}

`{source}`
"#
    );
    let _ = write!(
        html,
        r##"<h3>{title}</h3>
<figure style="margin:1em 0;overflow:auto"><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 680 390" role="img" aria-label="{title}" style="width:100%;min-width:520px;display:block;font:18px system-ui" text-anchor="middle" fill="#192d47">
<title>{title}</title><desc>{caption}</desc>
<defs><marker id="arrow" markerWidth="7" markerHeight="7" refX="6" refY="3" orient="auto"><path d="M0 0L6 3L0 6Z" fill="#546b86"/></marker></defs>
<rect width="680" height="390" rx="18" fill="#f5f8fc"/>
<g fill="white" stroke="#9baec6"><rect x="160" y="16" width="360" height="48" rx="10"/><rect x="160" y="119" width="360" height="48" rx="10"/></g>
<text x="340" y="46">{entry}</text><text x="340" y="149">{callee}</text>
<g fill="none" stroke="#546b86" stroke-width="2" marker-end="url(#arrow)">
<path d="M340 64V118"/><path d="M340 167V189H172V230"/><path d="M340 167V189H508V230"/>
<path d="M172 280V302H340V323"/><path d="M508 280V302H340V323"/></g>
<text x="354" y="96" font-size="16" text-anchor="start">{value} 和函数 {callback} 的地址</text>
<rect x="18" y="231" width="308" height="49" rx="10" fill="#e7f6f0" stroke="#16745f"/>
<rect x="354" y="231" width="308" height="49" rx="10" fill="#fff3dd" stroke="#b67418"/>
<text x="172" y="262" fill="#103a31">直接返回已有结果</text><text x="508" y="262" fill="#6b400c">后备调用 {callback}</text>
<rect x="90" y="324" width="500" height="48" rx="10" fill="#193853"/><text x="340" y="354" fill="white">{entry} 将结果交回调用方</text></svg>
<figcaption>{caption}</figcaption><small>{}</small></figure>"##,
        escape(&source)
    );
    // Extract the return node alone, even for one-line conditionals.
    // Avoid placing arbitrary comments or multi-line code in inline Markdown.
    if entry_lesson(m)
        && [&r.direct_source, &r.delegated_source].iter().all(|s| {
            s.len() <= 100
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" _();".contains(&b))
        })
    {
        for (code, text) in [
            (
                &r.direct_source,
                format!("已经有了结果，直接交回去。这一步没有调用 {callback}。"),
            ),
            (
                &r.delegated_source,
                format!(
                    "执行到这里，才通过 {} 调用 {callback}，再交回它的结果。",
                    r.parameter
                ),
            ),
        ] {
            let _ = writeln!(md, "\n`{code}`　{text}");
            let _ = write!(
                html,
                "<p><code>{}</code>　{}</p>",
                escape(code),
                escape(&text)
            );
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_proven_callback_return_adds_a_second_route() {
        let raw = "static inline void *dispatch(int size, void *(slow)(int)) {\n if (size > 10) { return slow(size); }\n void *ret = next();\n return ret;\n}";
        let src = Source {
            path: "src.h".into(),
            symbol: "dispatch".into(),
            start: 1,
            end: 2,
            definition: None,
        };
        let routes = analyze(raw, &src).unwrap();
        assert_eq!((routes.direct, routes.delegated), (4, 2));
        assert!(analyze(&raw.replace("slow(size)", "other(size)"), &src).is_none());
        assert!(analyze(&raw.replace("return ret;", "return slow(size);"), &src).is_none());
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 3;
        let wrapper = "void *fallback(int size) { return 0; }\nvoid *alloc(int size) {\n return dispatch(size, &fallback);\n}";
        m.code = vec![wrapper.lines().nth(2).unwrap().to_string()];
        m.local_facts = local_facts::collect(&m, wrapper).unwrap();
        let (mut md, mut html) = (String::new(), String::new());
        assert!(!render(&m, &mut md, &mut html));
        m.callback_routes = Some(routes);
        assert_eq!(
            calculation_steps::diagram::brief(&m)["kind"],
            "callback_returns"
        );
        assert!(render(&m, &mut md, &mut html));
        assert!(md.contains("```mermaid") && md.contains("调用 fallback") && html.contains("<svg"));
        for output in [&md,&html] {
            assert!(output.contains("哪条路会通过 slow 调用 fallback？"));
            assert!(output.contains("alloc 将结果交回调用方"));
        }
        assert!(html.contains("第 4 行直接返回") && !html.contains("<script"));
        let mut d: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        m.coverage = Some(
            decode(r#"{"stages":["entry"],"condition":"给定参数","observe":"直接返回调用结果"}"#)
                .unwrap(),
        );
        m.callback_routes.as_mut().unwrap().next = Some("later".into());
        assert!(cites_sample_return(&m, "条件失败时在第 2 行转交"));
        assert!(cites_sample_return(&m, "返回点 L4"));
        assert!(cites_sample_return(&m, "返回点（2 行）"));
        assert!(article_findings::evidence::advice_conflict(
            &m, &Value::Null, "explanation", "改为：取用失败时转交（2 行）"
        ).is_some());
        assert!(!cites_sample_return(&m, "第 24 行和第 3 行"));
        let mut payload = json!(m);
        payload["callback_routes"] = json!(m.callback_routes);
        payload["local_facts"] = json!(m.local_facts);
        let view = reader::page(&payload.to_string(), &compact(&d).unwrap()).unwrap();
        let chart = view["diagram"].as_str().unwrap();
        assert!(chart.contains("dispatch --> direct") && chart.contains("调用 fallback"));
        assert!(!view.to_string().contains("later") && !chart.contains("return slow"));
        let attempt = json!({"prediction":"值","reason":"参数","questions":[],
            "paths":["entry>dispatch>direct>result","entry>dispatch>invoke>result"],
            "reading":"先交出地址，必要时才调用"});
        let note = reader::handoff(&view, &attempt.to_string()).unwrap();
        assert!(note.contains(r#""status":"matched""#) && note.contains("先交出地址"));
        assert!(exercise(&m).unwrap().1.contains("&fallback"));
        link_next(&m, &mut d);
        assert!(
            d.followups.is_empty(),
            "never schedule outside the writing DAG"
        );
        m.callback_ctx = Some(callback::Context {
            targets: BTreeMap::from([("later".into(), "备用路径".into())]),
            incoming: Vec::new(),
        });
        link_next(&m, &mut d);
        link_next(&m, &mut d);
        assert_eq!(d.followups.len(), 1);
        assert_eq!(d.followups[0].target.as_deref(), Some("later"));
        let mut local = d.clone();
        local.followups = vec![callback::Followup {
            question: "本行传入什么？".into(),
            target: None,
            answer: Some(d.explanation.clone()),
        }];
        link_next(&m, &mut local);
        assert_eq!(local.followups.len(), 2);
        assert_eq!(local.followups[1].target.as_deref(), Some("later"));
        let mut full = local.clone();
        full.followups = (1..=4).map(|i| callback::Followup {
            question: format!("第 {i} 步传入什么？"),
            target: None,
            answer: Some(d.explanation.clone()),
        }).collect();
        let authored = full.followups.clone();
        link_next(&m, &mut full);
        link_next(&m, &mut full);
        assert_eq!(full.followups.len(), 5);
        assert_eq!(full.followups[..4], authored);
        assert_eq!(full.followups[4], d.followups[0]);
        assert!(callback::check_body(&m, &full.followups, &full.explanation).is_ok());
        full.followups[4].question = "可以多写一个问题吗？".into();
        assert!(callback::check_body(&m, &full.followups, &full.explanation).is_err());
        let (page, _) = render_article(&m, &d);
        article_blocks::verify(&page, &m, &d).unwrap();
        assert!(page.contains("`return slow(size);`") && page.contains("`return ret;`"));
        assert!(page.find("return dispatch").unwrap() < page.find("先认识这些词").unwrap());
        assert!(page.find("小结与自检").unwrap() < page.find("::: details").unwrap());
        assert!(article_blocks::verify(
            &page.replacen("return dispatch", "return other", 1),
            &m,
            &d
        )
        .is_err());
        let (_, html) = render_article(&m, &d);
        assert!(html.contains("<details>") && html.contains("dispatch(size, &amp;fallback)"));
        assert!(html.contains("</details>"));
        assert!(
            article_blocks::verify(&page.replace("调用 fallback", "调用 other"), &m, &d).is_err()
        );
    }
}
