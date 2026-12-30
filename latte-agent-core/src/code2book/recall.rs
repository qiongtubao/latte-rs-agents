//! Read only earlier lessons in this book. Do not mix in other projects,
//! global chat history, unreviewed manual drafts or future learning goals.
use super::*;

fn terms(text: &str) -> BTreeSet<String> {
    let chars: Vec<_> = text.chars().collect();
    chars
        .windows(2)
        .filter(|p| p.iter().all(|c| c.is_alphanumeric()))
        .map(|pair| pair.iter().collect::<String>())
        .filter(|s| {
            !matches!(
                s.as_str(),
                "能判" | "判断" | "什么" | "如何" | "哪个" | "是否" | "调用" | "这次" | "一个"
            )
        })
        .collect()
}

pub(super) fn earlier(
    project: &Path,
    book: &str,
    outline: &Outline,
    current: &Article,
) -> Vec<(String, String)> {
    let Some(reader) = &current.reader else {
        return vec![];
    };
    let query = terms(&format!(
        "{} {} {}",
        current.title, current.question, reader.goal
    ));
    let mut hashes = BTreeMap::<String, String>::new();
    let mut ranked = vec![];
    let mut prev = None;
    for (index, (ch, a)) in outline
        .parts
        .iter()
        .flat_map(|p| &p.chapters)
        .flat_map(|ch| ch.articles.iter().map(move |a| (ch, a)))
        .enumerate()
    {
        if a.key == current.key {
            break;
        }
        prev = Some(index);
        let Some(step) = &a.reader else { continue };
        if !key(&a.key) || !key(&ch.key) {
            continue;
        }
        let path = published_draft(book, &ch.key, &a.key);
        let recap = (|| -> Option<String> {
            use std::io::Read;
            let file = board_context::open(project, &path).ok()??;
            let mut raw = vec![];
            file.take(2 * 1024 * 1024).read_to_end(&mut raw).ok()?;
            let data: Value = serde_json::from_slice(&raw).ok()?;
            if !publication::verified_blocks(&data).ok()?
                || !data["_blocks"]["dependencies"]
                    .as_object()?
                    .iter()
                    .all(|(k, v)| hashes.get(k).is_some_and(|h| v == h))
            {
                return None;
            }
            hashes.insert(a.key.clone(), publication::sha256(&raw));
            Some(data["recap"].as_str()?.chars().take(160).collect())
        })();
        let text = match recap {
            Some(summary) if !summary.trim().is_empty() => {
                format!("已核验正文小结 · {} · {}", a.title, summary)
            }
            _ => format!("大纲目标，未核实正文 · {} · {}", a.title, step.goal),
        };
        let score = query.intersection(&terms(&text)).count();
        if score >= 2 && a.key != reader.from {
            ranked.push((score, index, a.key.clone(), text));
        }
    }
    ranked.sort_by_key(|r| std::cmp::Reverse((r.0, r.1)));
    ranked
        .into_iter()
        .filter(|r| Some(r.1) != prev)
        .take(3)
        .map(|(_, _, key, text)| (format!("earlier-{key}"), text.chars().take(260).collect()))
        .collect()
}

#[test]
fn memory_is_bounded_and_excludes_future_direct_and_adjacent_lessons() {
    let dir = tempfile::tempdir().unwrap();
    let rows: Vec<_> = (0..9)
        .map(|i| {
            json!({
                "key":format!("lesson-{i}"), "title":"缓存取值", "question":"缓存中取到什么？",
                "reader":{"from":"lesson-2","goal":"判断缓存命中结果"},
                "source":{"path":"x.c","symbol":"run","start":1,"end":2}
            })
        })
        .collect();
    let outline: Outline = serde_json::from_value(
        json!({"title":"书","promise":"目标","parts":[{"title":"开始","goal":"入门",
        "chapters":[{"key":"ch","title":"查找","goal":"入门","articles":rows}]}]}),
    )
    .unwrap();
    let path = published_draft("demo", "ch", "lesson-5");
    atomic_write(dir.path(), &path, r#"{"recap":"未经审核的修改"}"#).unwrap();
    let a = &outline.parts[0].chapters[0].articles;
    let found = earlier(dir.path(), "demo", &outline, &a[7]);
    assert_eq!(
        found.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["earlier-lesson-5", "earlier-lesson-4", "earlier-lesson-3"]
    );
    assert!(found
        .iter()
        .all(|(_, v)| v.starts_with("大纲目标") && !v.contains("未经审核")));
    assert!(earlier(dir.path(), "demo", &outline, &a[0]).is_empty());
}
