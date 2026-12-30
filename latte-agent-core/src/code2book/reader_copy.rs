//! Read a heading before the body, with only the declared prerequisite in view.
use super::*;

pub(super) const GUIDE: &str = "先遮住正文试读标题。读者能分清谁把什么交给谁吗？转交请求和交回结果方向相反，要写明对象，不能让人以为先拿到结果再转交请求。标题从熟悉的操作切入，正文问题再给具体情境，不能复述标题或提前揭晓要判断的结果。用日常中文说清用途，把陌生的代码常量和术语留给正文。先把疑问句改读成陈述，核对它暗含的前提。失败时不要把尝试、读到候选值说成已经取得结果。若有同主题先修篇，沿用已学操作，追问本篇新增的判断。先修文案只用于区分两篇分工，不作源码依据，也不代表两次实验连续发生。";

pub(super) fn prior_in_topic<'a>(outline: &'a Outline, article: &Article) -> Option<&'a Article> {
    let from = &article.reader.as_ref()?.from;
    let topic = article.topic.as_ref()?;
    if from == "base" {
        return None;
    }
    outline_articles(outline)
        .take_while(|a| a.key != article.key)
        .find(|a| a.key == *from && a.topic.as_ref() == Some(topic))
}

// Project only the reader-facing question. Never carry another experiment,
// pending gap or citation into the current article's evidence.
pub(super) fn bridge(outline: &Outline, article: &Article) -> Option<Value> {
    let a = prior_in_topic(outline, article)?;
    Some(json!({"title":a.title,"question":a.question,"goal":a.reader.as_ref()?.goal}))
}

// A shared theme describes the group, not a promise each excerpt makes.
pub(super) fn role(outline: &Outline, article: &Article) -> &'static str {
    if prior_in_topic(outline, article).is_some() {
        "先修篇已经提出了一个问题。本篇从主例 condition 提取一项新的判断条件，问它怎样决定主例 observe 的结果。标题和目标都要体现这项新判断。不要只在先修问题上增加一个现象再问同一个结论。对照例仅用于检验，不要把先修篇和本篇拼成一次调用。"
    } else if article.topic.is_some()
        && outline_articles(outline).any(|a| {
            a.topic == article.topic && a.reader.as_ref().is_some_and(|r| r.from == article.key)
        })
    {
        "这是同主题的先修篇。只解释主例中哪一步触发什么可见结果。不要提前回答整组问题，不要把一个结果当成确认根因的充分条件。把进一步判断留给后篇。"
    } else {
        ""
    }
}

fn same_followup(left: &str, right: &str) -> bool {
    let tail = |s: &str| s.rsplit_once(['，', ',']).map(|(_, t)| sentence(t));
    match (tail(left), tail(right)) {
        (Some(a), Some(b)) => a == b && a.chars().count() >= 8,
        _ => false,
    }
}

pub(super) fn check_question(prior: &str, question: &str) -> Result<(), String> {
    if sentence(prior) == sentence(question) {
        return Err("正文问题重复同主题先修篇。保留读者已知条件，改问本篇实验新增的判断。".into());
    }
    Ok(())
}

pub(super) fn check_progress(
    outline: &Outline,
    article: &Article,
    question: &str,
) -> Result<(), String> {
    if let Some(prior) = prior_in_topic(outline, article) {
        check_question(&prior.question, question)?;
    }
    Ok(())
}

fn sentence(text: &str) -> String {
    // Keep meaningful operators and decimal points (e.g. > vs >=).
    text.trim()
        .trim_end_matches(['？', '?', '。', '！', '!'])
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '，' | ',' | '：' | ':'))
        .collect()
}

// Only reject unambiguous defects during an explicit copy edit. More
// context-sensitive observations stay advisory for old and new proposals.
pub(super) fn defect(topic: &str, title: &str, question: &str) -> Option<&'static str> {
    if !title.is_empty() && sentence(title) == sentence(question) {
        return Some("正文问题重复标题。保留标题，在问题中补入读者能观察的具体情境，再追问一步。");
    }
    // A named result of this very attempt presupposes success. Do not
    // reject questions about whether a read could succeed, or earlier reads.
    static EMPTY_TAKE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:当|如果|若)?(?:缓存|队列|栈|列表|容器)(?:里|中)?(?:已经?|为)?(?:空|无剩余位置|没有可用(?:对象|元素|指针|数据))(?:时|的情况下)?[，,](?:能不能|能否|是否可以|可以|还要|应该|怎样|如何)?(?:把|将)?(?:这次|本次)(?:取走|取出|拿到|取得)的(?:值|指针|对象|元素|数据)").unwrap()
    });
    for (field, text) in [("标题", title), ("正文问题", question)] {
        if EMPTY_TAKE.is_match(&text.replace(' ', "")) {
            return Some(if field == "标题" {
                "标题以容器为空为前提，却又假定本次已取到结果。改问是否能取到。"
            } else {
                "正文问题以容器为空为前提，却又假定本次已取到结果。改问怎样判断是否取到，或失败时返回什么。"
            });
        }
    }
    static RESULT_FIRST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(拿到|得到)了?(指针|返回值)后?[，, ]*(为何要|为什么要|再|又)转?交给(其他|别的|另一个|另一)函数").unwrap()
    });
    if topic.contains("指针")
        && ["算", "交回", "返回", "从哪"]
            .iter()
            .any(|w| topic.contains(w))
        && RESULT_FIRST.is_match(title)
    {
        return Some("标题容易让人以为先拿到指针，再把指针交给别的函数。请区分向内传递的申请和向外交回的指针，明确问谁交回结果。");
    }
    None
}

pub(super) fn advice(outline: &Outline, article: &Article) -> Vec<String> {
    let (Some(topic), Some(reader)) = (&article.topic, &article.reader) else {
        return vec![];
    };
    let mut notes = Vec::new();
    if let Some(reason) = defect(&topic.question, &article.title, &article.question) {
        notes.push(reason.into());
    }
    if let Err(reason) = check_progress(outline, article, &article.question) {
        notes.push(reason);
    } else if prior_in_topic(outline, article)
        .is_some_and(|p| same_followup(&p.question, &article.question))
    {
        notes.push(
            "两篇结尾追问相同。核对是否有不同判断，若只补充了现象，改问新条件如何影响结果。".into(),
        );
    }
    let prior = outline_articles(outline)
        .take_while(|a| a.key != article.key)
        .find(|a| a.key == reader.from)
        .and_then(|a| a.reader.as_ref())
        .map_or("", |r| r.goal.as_str());
    let known = planning::tokens(prior);
    let mut seen = BTreeSet::new();
    for (field, text) in [("标题", &article.title), ("正文问题", &article.question)] {
        for token in planning::tokens(text) {
            // Avoid flagging public operations, units and schematic variables.
            if token.len() < 3
                || !token
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                || !token.bytes().any(|c| c.is_ascii_uppercase())
                || matches!(
                    token,
                    "API" | "CPU" | "RAM" | "URL" | "HTTP" | "JSON" | "SQL" | "UTF8"
                )
            {
                continue;
            }
            if !planning::tokens(&topic.question).contains(token)
                && topic.question.contains("什么错误")
                && token.starts_with('E')
                && ["返回", "得到", "收到", "设置为"].iter().any(|v| {
                    text.contains(&format!("{v} {token}")) || text.contains(&format!("{v}{token}"))
                })
            {
                notes.push(format!("{field}已写出 {token}，阅读主题却要读者判断错误结果。把具体错误码留给正文，题面只给触发条件。"));
            } else if !known.contains(token) && seen.insert(token) {
                notes.push(format!("{field}中的 {token} 未在前置学习目标中出现。请核对是否需要先用中文解释它的用途。"));
            }
        }
    }
    if article.question.contains("还是")
        && article
            .title
            .split_once("不是先")
            .is_some_and(|(first, _)| first.contains("先"))
        && !article.title.contains(['？', '?'])
    {
        notes.push("标题已否定一种先后顺序，正文问题却让读者二选一。建议把判断留给读者。".into());
    }
    notes
}

#[test]
fn distinguishes_return_from_delegation_and_detects_repetition() {
    let topic = "调用 malloc 后，指针为什么不是它自己算出来的？";
    assert!(defect(
        topic,
        "调用 malloc 拿到指针，为何要交给别的函数？",
        "谁交回指针？"
    )
    .is_some());
    for title in [
        "调用 malloc 后，谁把指针交回来？",
        "调用入口把申请交给另一个函数，谁交回结果？",
        "拿到指针后，为什么要交给调用方？",
    ] {
        assert!(defect(topic, title, "入口会改动返回值吗？").is_none());
    }
    assert!(defect(topic, "申请 64 字节会怎样", "申请64字节会怎样？").is_some());
    assert!(defect(topic, "申请 64 字节会怎样", "申请 65 字节会怎样？").is_none());
}

#[test]
fn advisory_checks_distinguish_prerequisites_from_answer_leaks() {
    let a = json!({"key":"a","title":"申请失败","question":"申请会失败吗？",
        "source":{"path":"lib.c","symbol":"run","start":1,"end":2},
        "reader":{"from":"base","goal":"能判断是否返回 EINVAL"},"topic":{"question":"会得到什么错误？"}});
    let mut b = a.clone();
    b["key"] = json!("b");
    b["reader"]["from"] = json!("a");
    b["question"] = json!("为什么返回 EINVAL？");
    let mut outline: Outline=decode(&json!({"title":"书","promise":"目标","parts":[{"title":"开始","goal":"入门","chapters":[{"key":"ch","title":"第一章","goal":"理解","articles":[a,b]}]}]}).to_string()).unwrap();
    let notes = |book: &Outline| advice(book, &book.parts[0].chapters[0].articles[1]);
    assert!(notes(&outline)[0].contains("已写出 EINVAL"));
    outline.parts[0].chapters[0].articles[1]
        .topic
        .as_mut()
        .unwrap()
        .question = "如何处理 EINVAL？".into();
    assert!(notes(&outline).is_empty());
    outline.parts[0].chapters[0].articles[1]
        .reader
        .as_mut()
        .unwrap()
        .from = "base".into();
    assert!(notes(&outline)[0].contains("前置学习目标"));
    assert!(defect("何时进入？", "大小 > 8 时进入吗", "大小 >= 8 时进入吗？").is_none());
}

#[test]
fn rejects_assumed_success_without_blocking_a_real_question() {
    let bad = "缓存已无剩余位置时，能不能把这次取走的值交给调用方继续使用？";
    assert!(defect("能取到吗？", "缓存为空时", bad)
        .unwrap()
        .contains("正文问题"));
    assert!(defect(
        "能取到吗？",
        "队列为空时，本次取出的元素交给谁",
        "应该返回什么？"
    )
    .unwrap()
    .contains("标题"));
    for question in [
        "缓存已无剩余位置时，能不能取走一个值？",
        "缓存已空时，能不能把上次取走的值交给调用方？",
        "缓存已空时，这次读到的值能交给调用方吗？",
        "取走最后一个值后缓存空了，这次取走的值还能用吗？",
        "快速尝试失败就说明缓存空了吗？",
    ] {
        assert!(defect("能取到吗？", "取值", question).is_none());
    }
}

#[test]
fn bridge_requires_an_earlier_declared_prerequisite_in_the_same_topic() {
    let a = json!({"key":"a","title":"第一次尝试","question":"申请 64 字节会怎样？",
        "source":{"path":"lib.c","symbol":"secret","start":1,"end":2},
        "reader":{"from":"base","goal":"能判断申请是否成功"},"topic":{"question":"能取到吗？","gap":"什么是缓存？"}});
    let mut b = a.clone();
    b["key"] = json!("b");
    b["reader"]["from"] = json!("a");
    let outline: Outline=decode(&json!({"title":"书","promise":"目标","parts":[{"title":"开始","goal":"入门","chapters":[{"key":"ch","title":"第一章","goal":"理解","articles":[a,b]}]}]}).to_string()).unwrap();
    let articles = &outline.parts[0].chapters[0].articles;
    let mut target = articles[1].clone();
    assert_eq!(
        bridge(&outline, &target).unwrap(),
        json!({"title":"第一次尝试","question":"申请 64 字节会怎样？","goal":"能判断申请是否成功"})
    );
    assert!(check_progress(&outline, &target, "申请64字节会怎样?").is_err());
    assert!(check_progress(&outline, &target, "申请65字节会怎样？").is_ok());
    assert!(role(&outline, &target).contains("新的判断条件"));
    assert!(role(&outline, &articles[0]).contains("留给后篇"));
    assert!(same_followup(
        "标记是假，这能说明缓存真的空了吗？",
        "标记是假且位置不变，这能说明缓存真的空了吗？"
    ));
    assert!(!same_followup(
        "输入正数，结果如何？",
        "输入负数，结果如何？"
    ));
    assert!(advice(&outline, &target)
        .iter()
        .any(|n| n.contains("重复同主题")));
    target.topic.as_mut().unwrap().question = "另一个问题？".into();
    assert!(bridge(&outline, &target).is_none());
    let mut first = articles[0].clone();
    first.reader.as_mut().unwrap().from = "b".into();
    assert!(bridge(&outline, &first).is_none());
}
