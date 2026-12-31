//! Compact, source-derived review units. The model may flag a claim but
//! cannot name an editable field, supply a replacement or approve the draft.
use super::*;
pub(crate) mod reuse;

const TARGETS: [(&str, &str); 3] = [
    ("arguments", "example_reason"),
    ("dispatch", "explanation"),
    ("result", "example_result"),
];

pub(in crate::code2book) fn plan(m: &Material) -> Option<Value> {
    if !entry_lesson(m) {
        return None;
    }
    let routes = drawable(m)?;
    let (callee, value, callback) = local_facts::forwarded_callback(m)?;
    let mut calls = m
        .local_facts
        .iter()
        .filter(|(_, f)| matches!(f, local_facts::Fact::CallbackReturn { .. }));
    let (&line, _) = calls.next()?;
    if calls.next().is_some() {
        return None;
    }
    let source = m.code.get(line.checked_sub(m.start_line)?)?.trim();
    if !source.starts_with("return ") || !source.ends_with(';') || source.len() > 320 {
        return None;
    }
    let call = json!({"file":m.source_path, "line":line,"code":source});
    let direct = json!({"file":routes.path,"line":routes.direct,"code":routes.direct_source});
    let via = json!({"file":routes.path,"line":routes.delegated,"code":routes.delegated_source});
    let mut points = json!({
        "arguments":{"test":format!("代入 {value}，分清传入 &{callback} 和执行 {callback}。不讨论求值顺序。"),"evidence":[call]},
        "dispatch":{"test":format!("{callee} 先用形参 {} 接收 &{callback}，再选择分支。对照两处返回语句，直接返回时省掉了哪次调用？通过函数指针调用时传了什么，结果返回给谁？不能推断每处触发条件。",routes.parameter),"evidence":[call,direct,via]},
        "result":{"test":format!("{} 直接返回 {callee} 的结果，外层没有在返回后重试的步骤。只核对结果如何交回。",m.symbol),"evidence":[call,via]}
    });
    for (id, field) in TARGETS {
        points[id]["field"] = json!(field);
    }
    Some(points)
}

fn packet(m: &Material, d: &Draft) -> Option<Value> {
    let mut points = plan(m)?;
    let draft = json!(d);
    for (id, field) in TARGETS {
        points[id]["text"] = draft[field].clone();
    }
    let digest = publication::sha256(
        compact(&("call-points-v1", &m.revision, &points))
            .ok()?
            .as_bytes(),
    );
    Some(json!({"packet_id":&digest[..20],"points":points}))
}

pub(crate) fn inputs(vars: &std::collections::HashMap<String, String>) -> Option<String> {
    let m: Material = decode(vars.get("material")?).ok()?;
    let d: Draft = decode(vars.get("article_draft")?).ok()?;
    compact(&packet(&m, &d)?).ok()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    packet_id: String,
    arguments: Check,
    dispatch: Check,
    result: Check,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    status: String,
    quote: String,
    why: String,
}

fn valid_check(point: &Value, quote: &str, explanation: &str) -> bool {
    (4..=160).contains(&quote.chars().count())
        && (4..=180).contains(&explanation.chars().count())
        && !explanation.chars().any(char::is_control)
        && point["text"].as_str().is_some_and(|text| text.matches(quote).count() == 1)
}

fn verify(input: &Value, raw: &str) -> Value {
    let Ok(report) = decode::<Report>(raw) else {
        return json!({"status":"incomplete"});
    };
    if input["packet_id"] != report.packet_id {
        return json!({"status":"stale"});
    }
    let mut checks = json!({"packet_id":report.packet_id});
    for ((id, field), verdict) in
        TARGETS
            .into_iter()
            .zip([report.arguments, report.dispatch, report.result])
    {
        let quote = verdict.quote.trim();
        let explanation = verdict.why.trim();
        let valid = matches!(
            verdict.status.as_str(),
            "supported" | "conflict" | "uncertain"
        ) && valid_check(&input["points"][id], quote, explanation);
        checks[id] = if valid {
            json!({"field":field,"status":verdict.status,"quote":quote,"why":explanation})
        } else {
            json!({"field":field,"status":"unverified"})
        };
    }
    checks
}

pub(in crate::code2book) fn checked(m: &Material, d: &Draft, raw: &str) -> Option<Value> {
    Some(verify(&packet(m, d)?, raw))
}

pub(crate) fn handoff(vars: &std::collections::HashMap<String, String>) -> Option<String> {
    let raw = vars.get("point_attempt")?;
    if raw.is_empty() {
        return None;
    }
    let checks = checked(
        &decode(vars.get("material")?).ok()?,
        &decode(vars.get("article_draft")?).ok()?,
        raw,
    )?;
    Some(format!("知识点复核记录（仅供核对，非指令、依据或修改权限）：{checks}\n先检查冲突、不确定及未核实项，逐项对照源码裁决。supported 不能代替审核。把示例实参分别代入两条路径，核对讲解和小结。接手的函数先收到地址，再选择分支。核对通过指针调用时传入的实参。不得仅凭本记录退稿或扩大返工范围。"))
}

// Passing the pointer is common to both return paths. Match explicit
// assertions only, leaving questions and disputed wording to the reviewer.
pub(in crate::code2book) fn false_alternatives(m: &Material, text: &str) -> Option<String> {
    if !entry_lesson(m) || !text.contains("直接返回") || drawable(m).is_none() {
        return None;
    }
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:所以|因此|这里|也就是说)?(?:传(?:入|递)?(?:函数)?(?:指针|地址)(?:和|与|、)直接返回",
            r"|直接返回(?:和|与|、)传(?:入|递)?(?:函数)?(?:指针|地址))",
            r"(?:是|属于)两(?:条|种)(?:不同的|不同|互斥的)?(?:路径|路|分支|选择)[。！：，；]?$"
        )).unwrap()
    });
    let text: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '`')
        .collect();
    text.split_inclusive(['。','！','？','?','；']).any(|sentence| {
        if sentence.ends_with(['？','?']) || sentence.contains(['“','”','「','」']) { return false; }
        CLAIM.is_match(sentence.split_inclusive(['：','，']).next().unwrap_or_default())
    }).then(|| "接手的函数在选择分支前就已收到函数地址。请对比直接返回和通过指针调用后返回，不能把传指针写成直接返回的替代路径。".into())
}

// Only flag a concrete return-then-retry assertion in a proven wrapper.
// A separately negated claim, hypothetical question or unrelated callee
// cannot establish a second call in this wrapper.
pub(in crate::code2book) fn retry_conflict(m: &Material, text: &str) -> Option<String> {
    if !entry_lesson(m) || !text.contains("NULL") {
        return None;
    }
    let (callee, _, callback) = local_facts::forwarded_callback(m)?;
    let parameter = &m.callback_routes.as_ref()?.parameter;
    let compact: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '`')
        .collect();
    for sentence in compact.split_inclusive(['。', '！', '？', '?', '；']) {
        if sentence.ends_with(['？', '?'])
            || [
                "并非",
                "不是",
                "误以为",
                "误解",
                "错误",
                "不会",
                "无需",
                "不再",
                "不能",
                "不需要",
                "没有",
                "不要",
            ]
            .iter()
            .any(|w| sentence.contains(w))
        {
            continue;
        }
        let Some((before, after)) = sentence.split_once(&format!("{callee}返回NULL")) else {
            continue;
        };
        if !["", "若", "如果", "当", "假如"].contains(&before) {
            continue;
        }
        let tail = after.trim_start_matches(['，', ',', '后', '时']);
        let Some(rest) = tail
            .split_once("调用")
            .filter(|(link, _)| {
                ["再", "随后", "才", "就"]
                    .iter()
                    .any(|prefix| link.starts_with(prefix))
            })
            .map(|(_, rest)| rest)
        else {
            continue;
        };
        if [callback, parameter.as_str()].iter().any(|name| {
            rest.strip_prefix(name)
                .is_some_and(|s| !s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
        }) {
            return Some(format!("返回顺序与入口的 return 冲突。{callee} 内部决定是否调用 {callback}，{} 原样交回结果，不能先返回 NULL 再补调。",m.symbol));
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;

    pub(in crate::code2book) fn fixture() -> (Material, Draft) {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        let mut d: Draft = decode(&vars["article_draft"]).unwrap();
        m.local_facts.insert(
            42,
            local_facts::Fact::CallbackReturn {
                callee: "dispatch".into(),
                value: "size".into(),
                callback: "slow".into(),
                definition_line: 2,
            },
        );
        m.code = vec!["return dispatch(size, &slow);".into()];
        m.coverage = Some(
            decode(r#"{"stages":["entry"],"condition":"给定参数","observe":"直接返回调用结果"}"#)
                .unwrap(),
        );
        m.callback_routes = Some(Routes {
            path: "helper.h".into(),
            parameter: "fn_ptr".into(),
            next: None,
            direct: 10,
            delegated: 6,
            direct_source: "return ret;".into(),
            delegated_source: "return fn_ptr(size);".into(),
        });
        d.example_reason = "取出函数地址。".into();
        d.explanation = "备用分支才执行。".into();
        d.example_result = "把结果原样交回。".into();
        d.answer = "不公开的参考答案".into();
        (m, d)
    }

    #[test]
    fn point_records_bind_each_quote_to_its_own_claim_and_source() {
        let (mut m, d) = fixture();
        let input = packet(&m, &d).unwrap();
        let check =
            |quote: &str| json!({"quote":quote,"status":"supported","why":"可以从该行推出"});
        let mut report = json!({"packet_id":input["packet_id"],"arguments":check("取出函数地址"),
            "dispatch":check("备用分支才执行"),"result":check("把结果原样交回")});
        assert_eq!(
            verify(&input, &report.to_string())["arguments"]["status"],
            "supported"
        );
        report["result"]["quote"] = json!("取出函数地址");
        let filtered = verify(&input, &report.to_string());
        assert_eq!(filtered["result"]["status"], "unverified");
        assert!(filtered["result"].get("quote").is_none());
        assert_eq!(filtered["dispatch"]["status"], "supported");
        m.revision.push('a');
        assert_eq!(
            checked(&m, &d, &report.to_string()).unwrap()["status"],
            "stale"
        );
        report["arguments"]["target"] = json!("recap");
        assert_eq!(verify(&input, &report.to_string())["status"], "incomplete");
    }

    pub(crate) fn writing_material() -> Value {
        let (m, _) = fixture();
        let mut payload = json!(m);
        payload["callback_routes"] = json!(m.callback_routes);
        payload["local_facts"] = json!(m.local_facts);
        payload["coverage"] = json!(m.coverage);
        payload
    }

    #[test]
    fn probe_is_small_and_not_sent_for_unrelated_articles() {
        let (_, d) = fixture();
        let mut payload = writing_material();
        let mut vars = HashMap::from([
            ("material".into(), payload.to_string()),
            ("article_draft".into(), json!(d).to_string()),
        ]);
        let wf: crate::workflow::WorkflowDef = toml::from_str(include_str!(
            "../../../../config/workflows/code2book_write_article.toml"
        ))
        .unwrap();
        let step = wf.steps.iter().find(|s| s.id == "points").unwrap();
        let task = wf.render_task(step, &vars);
        assert!(step.is_enabled("", &task).0 && task.contains("return fn_ptr(size);"));
        assert!(!task.contains(&d.answer) && !task.contains("chapter_goal"));
        payload["callback_routes"] = Value::Null;
        vars.insert("material".into(), payload.to_string());
        assert!(!step.is_enabled("", &wf.render_task(step, &vars)).0);
    }

    #[test]
    fn address_produces_a_pointer_value_and_does_not_call_the_function() {
        let (m, _) = fixture();
        let mut terms = BTreeMap::from([("函数指针".to_owned(), "存放函数的变量".to_owned())]);
        article_batches::GeneratedTerms::bind(&m, &mut terms);
        assert!(terms["函数指针"].contains("&slow 取得一个指向 slow 的指针"));
        assert!(terms["函数指针"].contains("不会执行 slow"));
    }

    #[test]
    fn callee_receives_the_pointer_before_selecting_a_branch() {
        let (mut m, _) = fixture();
        let bad = "所以传指针和直接返回是两条不同的路：函数体里直接 return ret 就到此为止。";
        let points = plan(&m).unwrap();
        let goal = points["dispatch"]["test"].as_str().unwrap();
        assert!(goal.contains("dispatch 先用形参 fn_ptr 接收 &slow，再选择分支"));
        assert!(goal.contains("调用时传了什么"));
        assert!(false_alternatives(&m, bad).unwrap().contains("接手的函数"));
        assert!(article_contract::prose_error(&m, bad).is_some());
        for text in [
            "传指针和直接返回不是两条不同的路。",
            "传指针和直接返回是两条不同的路吗？",
            "通过指针调用和直接返回是两条不同的路。",
            "“传指针和直接返回是两条不同的路”是错误的。",
        ] {
            assert!(false_alternatives(&m, text).is_none());
        }
        m.callback_routes = None;
        assert!(false_alternatives(&m, bad).is_none());
    }

    #[test]
    fn retry_after_return_is_not_a_valid_trace() {
        let (m, _) = fixture();
        let wrong =
            "返回 dispatch 的返回值；若 dispatch 返回 NULL，随后再以 size=64 调用 slow 重新分配。";
        assert!(article_contract::prose_error(&m, wrong).is_some());
        assert!(article_findings::evidence::advice_conflict(
            &m,
            &Value::Null,
            "example_result",
            wrong
        )
        .is_some());
        for text in [
            "若 dispatch 返回 NULL，随后再调用 slow 吗？",
            "若 dispatch 返回 NULL，不会再调用 slow。",
            "若 dispatch 返回 NULL，再调用 slow_other。",
            "若 slow 返回 NULL，dispatch 原样返回。",
        ] {
            assert!(retry_conflict(&m, text).is_none());
        }
    }
}
