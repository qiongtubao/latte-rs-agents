//! Transport for fresh outlines only. Resolve order locally and keep the
//! original record indexes stable until the whole batch passes validation.
use super::*;

pub(crate) fn decoder(survey: &str) -> Option<crate::workflow::submission::RecordDecoder> {
    let survey: Survey = decode(survey).ok()?;
    Some(std::sync::Arc::new(move |records| {
        assemble(records, survey.route.as_ref())
    }))
}

#[derive(Deserialize)]
#[serde(tag = "record", rename_all = "lowercase", deny_unknown_fields)]
enum Record {
    Book {
        title: String,
        promise: String,
    },
    Part {
        title: String,
        goal: String,
    },
    Chapter {
        key: String,
        title: String,
        goal: String,
    },
    Article(Box<Article>),
    End {},
}

fn assemble(records: &[Value], route: Option<&planning::Route>) -> Result<Value, String> {
    let mut outline = Outline {
        title: String::new(),
        promise: String::new(),
        parts: Vec::new(),
    };
    let mut count = 0;
    let mut finished = false;
    let mut issues = Vec::new();
    for (i, row) in records.iter().enumerate() {
        let issue = |reason: &str| format!("/records/{i} {reason}");
        let mut item = row.clone();
        let kind = item.get("record").and_then(Value::as_str);
        if kind == Some("article") {
            if let Some(route) = route {
                route.expand_draft_experiment(&mut item);
            }
        }
        let record = match Record::deserialize(item) {
            Ok(record) => record,
            Err(error) => {
                issues.push(issue(&error.to_string()));
                continue;
            }
        };
        match record {
            Record::Book { title, promise } if i == 0 => {
                outline.title = title;
                outline.promise = promise;
            }
            Record::Part { title, goal } if i > 0 => {
                outline.parts.push(Part {
                    title,
                    goal,
                    chapters: Vec::new(),
                });
            }
            Record::Chapter { key, title, goal } => {
                let Some(part) = outline.parts.last_mut() else {
                    if issues.is_empty() {
                        issues.push(issue("章之前缺少编"));
                    }
                    continue;
                };
                part.chapters.push(Chapter {
                    key,
                    title,
                    goal,
                    articles: Vec::new(),
                });
            }
            Record::Article(article) => {
                let Some(chapter) = outline.parts.last_mut().and_then(|p| p.chapters.last_mut())
                else {
                    if issues.is_empty() {
                        issues.push(issue("文章之前缺少章"));
                    }
                    continue;
                };
                chapter.articles.push(*article);
                count += 1;
            }
            Record::End {} if i + 1 == records.len() => finished = true,
            _ => issues.push(issue(
                "首行必须为 book，末行必须为 end，其余依次为 part、chapter、article",
            )),
        }
    }
    if !issues.is_empty() {
        issues.push("请一次替换以上位置的完整记录对象，保留其余记录。".into());
        return Err(issues.join("\n"));
    }
    if !finished
        || !(2..=24).contains(&count)
        || outline
            .parts
            .iter()
            .any(|p| p.chapters.is_empty() || p.chapters.iter().any(|c| c.articles.is_empty()))
    {
        return Err("记录不完整。每编须含章，每章须含文章，全书 2–24 篇，末行为 {\"record\":\"end\"}。请补齐后提交完整记录。".into());
    }
    serde_json::to_value(outline).map_err(|e| e.to_string())
}
