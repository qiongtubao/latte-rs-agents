//! Read a heading before the body, with only the declared prerequisite in view.
use super::*;

pub(super) const GUIDE: &str = "先遮住正文试读标题。读者能分清谁把什么交给谁吗？转交请求和交回结果方向相反，要写明对象，不能让人以为先拿到结果再转交请求。标题从熟悉的操作切入，正文问题再给具体情境，不能复述标题或提前揭晓要判断的结果。用日常中文说清用途，把陌生的代码常量和术语留给正文。";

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
