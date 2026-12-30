//! Pick one reading task before prose generation. Rebuild the same choice
//! from pinned material at publication and export. Never render model markup.
use super::*;
use callback::continuation::decision;

enum Plan<'a> {
    Guards(decision::Chart<'a>),
    Callback(&'a call_diagram::Routes),
    Origins {
        name: &'a str,
        read: usize,
        writes: &'a BTreeSet<usize>,
    },
    Text,
}

fn select(m: &Material) -> Plan<'_> {
    if let Some(routes) = call_diagram::drawable(m) {
        return Plan::Callback(routes);
    }
    if let Some(chart) = decision::chart(m) {
        return Plan::Guards(chart);
    }
    // Only the primary function has an unambiguous file and line range here.
    // Prefer a downstream read over an update inside the loop itself.
    let range = m.start_line..m.start_line.saturating_add(m.code.len());
    for guide in &m.calculation_steps {
        if guide.function != m.symbol || guide.caller_path.is_some() || guide.branch_line.is_some()
        {
            continue;
        }
        for step in guide.steps.iter().rev() {
            if !range.contains(&step.line) {
                continue;
            }
            for (name, writes) in &step.sources {
                if (2..=4).contains(&writes.len())
                    && writes.iter().all(|l| range.contains(l) && *l != step.line)
                    && name.len() <= 20
                    && name.is_ascii()
                    && identifier(name)
                {
                    return Plan::Origins {
                        name,
                        read: step.line,
                        writes,
                    };
                }
            }
        }
    }
    Plan::Text
}

pub(in crate::code2book) fn brief(m: &Material) -> Value {
    match select(m) {
        Plan::Guards(chart) => json!({
            "kind":"guard_exits", "source":m.source_path, "function":m.symbol,
            "guards":chart, "focus":"分清先取值和随后判空，区分两次提前返回。",
            "limit":"通过这两关仅代表继续执行。"
        }),
        Plan::Callback(routes) => json!({
            "kind":"callback_returns", "question":m.question,
            "source":m.source_path, "function":m.symbol,
            "returns":routes,
            "focus":"读图时先找到传入的地址，再对照直接返回和通过该地址调用的两条路。正文解释为什么可以推迟调用。",
            "limit":"两条路径是备选。不能从请求值断言本次走了哪条路。"
        }),
        Plan::Origins { name, read, writes } => json!({
            "kind":"value_origins","source":m.source_path,"function":m.symbol,
            "question":format!("第 {read} 行读到的 {name} 可能来自哪一次写入？"),
            "variable":name,"read":read,"writes":writes,
            "focus":"举例说明一条路径上哪个写入的值能到达读取点。",
            "limit":"箭头代表候选来源，不代表执行顺序。不能断言所有写入都会发生。"
        }),
        Plan::Text => {
            json!({"kind":"text","limit":"没有可核实的调用分流或多处写入来源。用原文和源码解释，不提图。"})
        }
    }
}

pub(in crate::code2book) fn render(m: &Material, md: &mut String, html: &mut String) -> bool {
    match select(m) {
        Plan::Guards(chart) => {
            chart.render(md, html);
            return true;
        }
        Plan::Callback(_) => return call_diagram::render(m, md, html),
        Plan::Text => (),
        Plan::Origins { name, read, writes } => {
            let title = format!("第 {read} 行读到的 {name} 可能从哪里来？");
            let caption = "每条箭头代表一种可能的来源。沿一次执行路径，只看读取前最后一次写入。";
            let _=write!(md,"\n### {title}\n\n```mermaid\nflowchart LR\n    dest[\"第 {read} 行读取 {name}\"]\n");
            let height = writes.len() * 60;
            let mid = height / 2;
            let _ = write!(
                html,
                r##"<h3>{title}</h3><figure style="margin:1em 0;overflow:auto"><svg viewBox="0 0 540 {height}" role="img" aria-label="{title}" style="display:block;width:100%;min-width:380px;font:15px system-ui;text-anchor:middle;fill:#183a57"><title>{title}</title><rect x="282" y="{}" width="254" height="56" rx="8" fill="#d9f4e9"/><text x="409" y="{mid}">第 {read} 行读取</text><text x="409" y="{}">{name}</text>"##,
                mid - 28,
                mid + 19
            );
            for (idx, line) in writes.iter().enumerate() {
                let y = idx * 60 + 30;
                let _ = writeln!(md, "    w{idx}[\"第 {line} 行写入\"] --> dest");
                let _ = write!(
                    html,
                    r##"<rect x="2" y="{}" width="164" height="44" rx="8" fill="#e1edfc"/><text x="84" y="{}">第 {line} 行写入</text><path d="M166 {y} C215 {y} 219 {mid} 271 {mid}" fill="none" stroke="#45698b" stroke-width="2"/>"##,
                    y - 22,
                    y + 5
                );
            }
            let _ = writeln!(md, "```\n\n{caption}");
            let _ = write!(
                html,
                r##"<path d="M270 {}l12 6-12 6Z" fill="#45698b"/></svg><figcaption>{caption}</figcaption></figure>"##,
                mid - 6
            );
        }
    }
    false // Keep the source walkthrough for value origins.
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_reaching_writes_are_planned_and_rendered() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.source_path = "example.c".into();
        m.symbol = "calc".into();
        m.start_line = 20;
        m.code="unsigned calc(unsigned n) {\nunsigned v;\nif (n) v = 3;\nelse v = 5;\nif (n > 1) { v = 7; return v; }\nreturn v;\n}".lines().map(String::from).collect();
        m.calculation_steps.clear();
        include_primary(&mut m);
        let plan = brief(&m);
        assert_eq!(plan["kind"], "value_origins");
        assert_eq!(plan["writes"], json!([22, 23]));
        let (mut md, mut html) = (String::new(), String::new());
        render(&m, &mut md, &mut html);
        for page in [md, html] {
            assert!(
                page.contains("第 22 行写入")
                    && page.contains("第 23 行写入")
                    && page.contains("第 25 行读取")
            );
            assert!(!page.contains("第 24 行写入"));
        }
        m.code.truncate(3);
        assert_eq!(brief(&m)["kind"], "text");
    }
}
