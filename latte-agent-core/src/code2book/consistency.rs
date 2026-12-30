//! Advisory copy checks. They never alter review receipts or the import tree.
use super::*;

#[derive(Serialize)]
pub(super) struct Scan {
    checked: usize,
    skipped: usize,
    findings: Vec<Finding>,
}

#[derive(Serialize)]
struct Finding {
    key: String,
    topic: String,
    question: String,
    goal: String,
    focus: Vec<String>,
    wording: Vec<String>,
}

pub(super) fn scan(outline: &Outline) -> Scan {
    let mut scan = Scan {
        checked: 0,
        skipped: 0,
        findings: Vec::new(),
    };
    for chapter in outline.parts.iter().flat_map(|p| &p.chapters) {
        for group in chapter.articles.chunk_by(|a, b| a.topic == b.topic) {
            for a in group {
                let (Some(t), Some(reader)) = (&a.topic, &a.reader) else {
                    scan.skipped += 1;
                    continue;
                };
                scan.checked += 1;
                let mut focus = Vec::new();
                let mut wording = reader_copy::advice(outline, a);
                // One member may legitimately cover a narrower numerical
                // example. Don't assign a group-wide promise to each member.
                let fields = [
                    ("标题", &a.title),
                    ("正文问题", &a.question),
                    ("学习目标", &reader.goal),
                ];
                if group.len() == 1 {
                    let mut reasons = BTreeMap::<String, Vec<&str>>::new();
                    for (field, text) in fields {
                        if let Err(why) =
                            iteration::alignment::check_focus(&t.question, [text, "", ""])
                        {
                            reasons.entry(why).or_default().push(field);
                        }
                    }
                    for (why, names) in reasons {
                        focus.push(format!("{}：{why}", names.join("、")));
                    }
                }
                // The new copy writer targets 32 characters for a goal. A
                // legacy goal within its original 60-character contract is valid.
                for (field, text) in fields {
                    if records::editorial::internal_name(text) {
                        wording.push(format!(
                            "{field}含内部标识符，可先说读者看见的操作，把函数名留给源码讲解。"
                        ));
                    }
                    let limit = if field == "标题" { 36 } else { 60 };
                    let len = text.chars().count();
                    if len > limit {
                        wording.push(format!("{field}有 {len} 字，建议缩到 {limit} 字以内。"));
                    }
                }
                match a.question.split_once(['？', '?']) {
                    None => wording.push("正文问题缺少问号，请写清读者要解决的一个问题。".into()),
                    Some((_, tail)) if !tail.trim().is_empty() => wording
                        .push("正文问题的问号后还有内容，请将答案或额外条件移到正文。".into()),
                    _ if records::editorial::stacked_questions(&a.question) => {
                        wording.push("正文问题连续追问多件事，请明确本篇的主问题。".into())
                    }
                    _ => {}
                }
                if !focus.is_empty() || !wording.is_empty() {
                    scan.findings.push(Finding {
                        key: a.key.clone(),
                        topic: t.question.clone(),
                        question: a.question.clone(),
                        goal: reader.goal.clone(),
                        focus,
                        wording,
                    });
                }
            }
        }
    }
    scan.findings.sort_by_key(|f| f.focus.is_empty());
    scan
}

pub(crate) fn scan_summary(cwd: &Path, id: &str) -> Option<String> {
    let book = snapshot(cwd, id).ok()?;
    let scan = scan(&book.outline);
    if scan.checked == 0 {
        return None;
    }
    let mut msg = format!(
        "目录检查覆盖 {} 篇，{} 篇需核对主题，{} 篇仅有措辞建议，{} 篇缺少主题或目标。",
        scan.checked,
        scan.findings.iter().filter(|f| !f.focus.is_empty()).count(),
        scan.findings.iter().filter(|f| f.focus.is_empty()).count(),
        scan.skipped
    );
    for f in scan.findings.iter().take(3) {
        if let Some(reason) = f.focus.first().or_else(|| f.wording.first()) {
            let _ = write!(msg, "\n[{}] {}", f.key, reason);
        }
    }
    if !scan.findings.is_empty() {
        msg.push_str("\n可在「目录检查」逐篇核对。以上为文案提示，不影响导入。");
    }
    msg.push('\n');
    Some(msg)
}

#[test]
fn distinguishes_focus_from_copy_and_skips_legacy_without_mutation() {
    let a = json!({"key":"a","title":"申请 100 字节","question":"换算出多少字节？",
        "source":{"path":"lib.c","symbol":"run","start":1,"end":2},
        "reader":{"from":"base","goal":"能区分两次查表的结果"},"topic":{"question":"为什么查两次表？"}});

    let mut b = a.clone();
    b["key"] = json!("b");
    b["topic"]["question"] = json!("如何处理？");
    b["question"] = json!("如何处理？直接返回。");
    let mut legacy = b.clone();
    legacy["key"] = json!("c");
    legacy.as_object_mut().unwrap().remove("reader");
    let mut outline:Outline=decode(&json!({"title":"书","promise":"目标","parts":[{"title":"开始","goal":"入门","chapters":[{"key":"ch","title":"第一章","goal":"理解","articles":[b,legacy,a]}]}]}).to_string()).unwrap();
    let before = compact(&outline).unwrap();
    let report = scan(&outline);
    assert_eq!(compact(&outline).unwrap(), before);
    assert_eq!(
        (report.checked, report.skipped, report.findings.len()),
        (2, 1, 2)
    );
    assert_eq!(report.findings[0].key, "a");
    assert!(report.findings[1].focus.is_empty());
    assert!(report.findings[1]
        .wording
        .iter()
        .any(|s| s.contains("问号后")));
    let articles = &mut outline.parts[0].chapters[0].articles;
    articles[2].question = "第一次查表后为什么还要查第二次？".into();
    articles[2].reader.as_mut().unwrap().goal = "字".repeat(35);
    assert_eq!(scan(&outline).findings.len(), 1);
}
