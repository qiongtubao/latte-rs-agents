//! Editorial emphasis is separate from the pinned observation and verdict.
use super::*;

pub(in crate::code2book) fn assign(
    book: &Book,
    a: &Article,
    data: &mut Value,
    containers: &Containers,
) {
    let focus = format!(
        "{} {} {}",
        a.title,
        a.question,
        a.reader.as_ref().map(|r| r.goal.as_str()).unwrap_or("")
    );
    let coverage = a
        .coverage
        .as_ref()
        .map(|c| format!("{} {}", c.condition, c.observe))
        .unwrap_or_default();
    let state_focus = [
        "写入",
        "写进",
        "赋值",
        "初始化变量",
        "状态变化",
        "更新字段",
        "设成",
        "设置为",
        "设为",
    ]
    .iter()
    .any(|s| focus.contains(s));
    let goal = planning::tokens(&focus);
    let mut terms = goal.clone();
    terms.extend(planning::tokens(&coverage));
    let later = outline_articles(&book.outline)
        .skip_while(|x| x.key != a.key)
        .skip(1)
        .filter(|x| {
            x.source.path == a.source.path
                && x.source.symbol == a.source.symbol
                && x.source.start > a.source.end
        })
        .collect::<Vec<_>>();
    for row in data["rows"].as_array_mut().into_iter().flatten() {
        let code = row["code"].as_str().unwrap_or_default();
        let kind = row["kind"].as_str().unwrap_or_default();
        let name = code.split('(').next().unwrap_or("").trim();
        let declared = code
            .split('=')
            .next()
            .unwrap_or("")
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .filter(|s| !s.is_empty())
            .next_back()
            .unwrap_or("");
        let diagnostic = matches!(
            name,
            "LOG" | "log" | "trace" | "debug" | "printf" | "fprintf" | "println"
        );
        let named_write = kind == "写入"
            && planning::tokens(code.split('=').next().unwrap_or(""))
                .intersection(&goal)
                .any(|s| s.len() >= 3 && !matches!(*s, "int" | "void" | "size_t"));
        let (level, reason, target) = if matches!(kind, "回调返回" | "直接返回")
            && !["内部", "何时", "分支", "哪条路径"]
                .iter()
                .any(|w| focus.contains(w))
        {
            (
                "support",
                "这是被调函数内部的返回例子，说明结果来源即可。",
                None,
            )
        } else if matches!(
            kind,
            "传参与返回" | "直接返回" | "回调返回" | "返回" | "判断" | "跳转"
        ) {
            ("core", "决定本段的分支或返回结果。", None)
        } else if named_write
            || (state_focus && (kind == "写入" || (kind == "声明" && code.contains('='))))
        {
            ("core", "本篇要追踪状态变化，这里初始化或更新了值。", None)
        } else if kind == "调用" && terms.contains(name) {
            ("core", "本篇主问题或示例明确点名了该调用。", None)
        } else if kind == "调用" && diagnostic {
            ("incidental", "本篇目标没有要求讲解这处日志或输出。", None)
        } else if kind == "声明"
            && !code.contains('=')
            && declared.len() >= 3
            && !terms.contains(declared)
        {
            let next = later
                .iter()
                .find(|x| planning::tokens(&x.question).contains(declared));
            if let Some(next) = next {
                (
                    "later",
                    "同一函数的后续问题直接使用这个变量，建议届时展开。",
                    Some(&next.key),
                )
            } else {
                ("support", "帮助理解局部变量，不展开额外主题。", None)
            }
        } else {
            ("support", "仅在解释主问题所需时简述。", None)
        };
        row["priority"] = json!({"level":level,"reason":reason,"target":target});
    }
    let Some(rows) = data["rows"].as_array_mut() else {
        return;
    };
    let core: BTreeSet<String> = rows
        .iter()
        .filter(|r| r["priority"]["level"] == "core")
        .filter_map(|r| r["id"].as_str().map(str::to_owned))
        .collect();
    for row in rows {
        let Some(parent) = row["id"].as_str().and_then(|id| containers.get(id)) else {
            continue;
        };
        if core.contains(parent) && row["priority"]["level"] != "incidental" {
            row["priority"] = json!({"level":"support","reason":"结合外层语句解释调用对结果的影响，无需单独展开。","parent":parent,"target":null});
        }
    }
}

// Do not change the order of the inventory, which is also the audit cursor.
pub(in crate::code2book) fn guidance(rows: &[Value]) -> Vec<Value> {
    let mut ordered = rows
        .iter()
        .filter(|r| r["priority"]["level"] != "incidental" && !r["priority"]["parent"].is_string())
        .collect::<Vec<_>>();
    ordered.sort_by_key(|r| match r["priority"]["level"].as_str() {
        Some("core") => 0,
        Some("later") => 1,
        _ => 2,
    });
    ordered
        .into_iter()
        .take(12)
        .map(|r| {
            json!([
                r["priority"]["level"],
                r["kind"],
                r["code"],
                r["note"],
                r["priority"]["target"]
            ])
        })
        .collect()
}

#[test]
fn goal_overrides_logging_heuristic_and_only_later_local_uses_are_linked() {
    let book:Book=serde_json::from_value(json!({
        "schema_version":SCHEMA,"revision":"test","format":"both",
        "outline":{"title":"同一函数","promise":"定位","parts":[{"title":"开始","goal":"跟踪","chapters":[{
            "key":"ch","title":"入口","goal":"核对","articles":[
                {"key":"first","title":"入口","question":"何时返回？","source":{"path":"a.c","symbol":"run","start":1,"end":4}},
                {"key":"other","title":"无关","question":"ind 的值？","source":{"path":"b.c","symbol":"other","start":5,"end":7}},
                {"key":"next","title":"索引","question":"如何给 ind 赋值？","source":{"path":"a.c","symbol":"run","start":5,"end":7}}
            ]}]}]}
    })).unwrap();
    let mut article = outline_articles(&book.outline).next().unwrap().clone();
    let mut data = json!({"rows":[{"kind":"调用","code":"LOG(x)"},{"kind":"声明","code":"int ind;"},{"kind":"形参","code":"(int x)"},{"kind":"返回","code":"return 0;"}]});
    assign(&book, &article, &mut data, &Containers::new());
    let r = data["rows"].as_array().unwrap();
    assert_eq!(r[0]["priority"]["level"], "incidental");
    assert_eq!(r[1]["priority"]["target"], "next");
    assert_eq!(r[2]["priority"]["level"], "support");
    let prompt = guidance(r);
    assert_eq!(prompt.len(), 3);
    assert_eq!(prompt[0][0], "core");
    article.question = "LOG 的实参是什么？".into();
    assign(&book, &article, &mut data, &Containers::new());
    assert_eq!(data["rows"][0]["priority"]["level"], "core");
    article.question = "哪些值被写入？".into();
    data["rows"][1]["code"] = json!("size_t n = size;");
    assign(&book, &article, &mut data, &Containers::new());
    assert_eq!(data["rows"][1]["priority"]["level"], "core");

    article.question = "把哪些字段写进 sopts？".into();
    let mut data = json!({"rows":[{"id":"a","kind":"写入","code":"opt.flag = load()"},{"id":"b","kind":"调用","code":"load()"}]});
    let groups = Containers::from([("b".into(), "a".into())]);
    assign(&book, &article, &mut data, &groups);
    assert_eq!(data["rows"][0]["priority"]["level"], "core");
    assert_eq!(data["rows"][1]["priority"]["parent"], "a");
    assert_eq!(guidance(data["rows"].as_array().unwrap()).len(), 1);
    article.question = "load 的实参是什么？".into();
    assign(&book, &article, &mut data, &groups);
    assert_eq!(data["rows"][1]["priority"]["level"], "core");
}
