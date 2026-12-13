//! Assemble an offline edition exclusively from reviewed drafts.
use super::*;
use ring::digest::{SHA256, digest};

fn sha256(bytes: &[u8]) -> String {
    digest(&SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(super) fn approval(material: &Material, draft: &Draft) -> Result<String, String> {
    Ok(sha256(compact(&(material, draft))?.as_bytes()))
}

struct Exporter {
    extension: &'static str,
    index: &'static str,
    embedded: fn(&str) -> String,
    check: fn(&str, &str, &BTreeSet<String>) -> Result<(), String>,
}

const EXPORTERS: &[Exporter] = &[
    Exporter {
        extension: "md",
        index: "README.md",
        embedded: str::to_owned,
        check: check_md,
    },
    Exporter {
        extension: "html",
        index: "index.html",
        embedded: escape,
        check: check_html,
    },
];

fn exporters(format: Format) -> impl Iterator<Item = &'static Exporter> {
    // HTML includes its editable Markdown source for existing book consumers.
    EXPORTERS
        .iter()
        .filter(move |e| format != Format::Md || e.extension == "md")
}

// Generated navigation only uses relative paths without anchors. Resolve
// against the in-memory edition, never against stale files on disk.
fn link(page: &str, target: &str, pages: &BTreeSet<String>) -> Result<(), String> {
    let mut path = Path::new(page).parent().unwrap().to_path_buf();
    for component in Path::new(target).components() {
        match component {
            Component::Normal(name) => path.push(name),
            Component::ParentDir if path.pop() => (),
            _ => return Err(format!("{page} 的链接越界：{target}")),
        }
    }
    if !pages.contains(path.to_str().unwrap_or_default()) {
        return Err(format!("{page} 的链接缺少目标：{target}"));
    }
    Ok(())
}

fn check_md(path: &str, text: &str, pages: &BTreeSet<String>) -> Result<(), String> {
    if !text.starts_with("# ") {
        return Err(format!("{path} 缺少标题"));
    }
    let mut fenced = false;
    for line in text.lines() {
        if line.starts_with("````") {
            fenced = !fenced;
        } else if !fenced {
            for rest in line.split("](").skip(1) {
                let (url, _) = rest
                    .split_once(')')
                    .ok_or_else(|| format!("{path} 链接不完整"))?;
                link(path, url, pages)?;
            }
        }
    }
    if fenced {
        return Err(format!("{path} 代码块未闭合"));
    }
    Ok(())
}

fn check_html(path: &str, text: &str, pages: &BTreeSet<String>) -> Result<(), String> {
    if !text.starts_with("<!doctype html>")
        || !text.contains("<style>")
        || !text.ends_with("</html>\n")
    {
        return Err(format!("{path} HTML 或内嵌样式不完整"));
    }
    for rest in text.split("<a href=\"").skip(1) {
        let (url, _) = rest
            .split_once('"')
            .ok_or_else(|| format!("{path} 链接不完整"))?;
        link(path, url, pages)?;
    }
    Ok(())
}

#[derive(Default)]
struct Edition {
    pages: Vec<(String, String)>,
    resources: BTreeMap<String, String>,
    articles: BTreeMap<String, String>,
}

impl Edition {
    fn assemble(cwd: &Path, id: &str, book: &Book) -> Result<Self, String> {
        let mut edition = Self::default();
        for chapter in chapters(book) {
            for article in &chapter.articles {
                let input = format!("{id}/{}/{}", chapter.key, article.key);
                let mut material = material(cwd, &input, book)?;
                let raw = std::fs::read_to_string(cwd.join(published_draft(
                    id,
                    &chapter.key,
                    &article.key,
                )))
                .map_err(|e| format!("文章 {input} 还没有可导出的审核稿：{e}"))?;
                let saved: Value = decode(&raw)?;
                if let Some(record) = saved.get("_verified_experiment") {
                    let record: Experiment =
                        serde_json::from_value(record.clone()).map_err(|e| e.to_string())?;
                    record.check(&input, &book.revision)?;
                    material.experiment = Some(record);
                }
                let draft = validate_draft(&raw, &material).map_err(|e| format!("{input}：{e}"))?;
                let signature = approval(&material, &draft)?;
                // Legacy drafts predate the digest and still pass the full draft checks.
                if saved
                    .get("_approval_sha256")
                    .is_some_and(|s| s != &signature)
                {
                    return Err(format!("{input} 的材料或正文与验收版本不符，请重新审阅"));
                }
                edition.articles.insert(input, signature);
                let mut sources = Vec::new();
                let mut source = |path: &str, start: usize, code: &[String]| {
                    let text = code.join("\n");
                    edition.resources.insert(
                        format!("{path}:{start}-{}", start + code.len() - 1),
                        sha256(text.as_bytes()),
                    );
                    sources.push(text);
                };
                source(&material.source_path, material.start_line, &material.code);
                for extra in &material.supporting_evidence {
                    source(&extra.source.path, extra.source.start, &extra.code);
                }
                let (md, html) = render_article(&material, &draft);
                let (md_path, html_path) = paths(id, &chapter.key, &article.key);
                let mut rendered =
                    BTreeMap::from([("md", (md_path, md)), ("html", (html_path, html))]);
                for exporter in exporters(book.format) {
                    let (path, body) = rendered
                        .remove(exporter.extension)
                        .ok_or("缺少格式渲染器")?;
                    for text in &sources {
                        if !body.contains(&(exporter.embedded)(text)) {
                            return Err(format!("{path} 未包含验收的源码片段"));
                        }
                    }
                    edition.pages.push((path, body));
                }
            }
        }
        edition.pages.extend(index_pages(cwd, id, book, true));
        Ok(edition)
    }

    fn validate(&self, root: &str, format: Format) -> Result<(), String> {
        let mut count = 0;
        for exporter in exporters(format) {
            let pages = self.pages.iter().filter(|(p, _)| {
                Path::new(p)
                    .extension()
                    .is_some_and(|e| e == exporter.extension)
            });
            let names: BTreeSet<_> = pages.clone().map(|(p, _)| p.clone()).collect();
            if !names.contains(&format!("{root}/{}", exporter.index))
                || names.len() != pages.clone().count()
            {
                return Err(format!("{} 缺少首页或存在重复路径", exporter.extension));
            }
            for (name, body) in pages {
                (exporter.check)(name, body, &names)?;
                count += 1;
            }
        }
        if count != self.pages.len() {
            return Err("存在未注册的导出格式".into());
        }
        Ok(())
    }
}

pub(super) fn export(cwd: &Path, topic: &str) -> Result<String, String> {
    let (id, name) = topic
        .trim()
        .split_once(char::is_whitespace)
        .ok_or("用法：/book-export <大纲 ID> md|html|both")?;
    if !key(id) {
        return Err("无效的大纲 ID".into());
    }
    let name = name.trim();
    let format: Format =
        serde_json::from_value(json!(name)).map_err(|_| "格式应为 md、html 或 both")?;
    let _guard = PUBLICATION.lock().unwrap_or_else(|e| e.into_inner());
    let retry = format!("/book-export {id} {name}");
    let status = format!(".latte/code2book/{id}/exports/{name}.json");
    let root = format!("docs/books/{id}");
    let mut record =
        json!({"schema_version":SCHEMA,"book":id,"format":format,"retry":retry,"status":"running"});
    let result = (|| -> Result<(), String> {
        let mut book = load_book(cwd, id)?;
        book.format = format;
        record["revision"] = json!(book.revision);
        let edition = Edition::assemble(cwd, id, &book)?;
        edition.validate(&root, format)?;
        record["articles"] = json!(edition.articles);
        record["embedded_sources"] = json!(edition.resources);
        record["pages"] = json!(
            edition
                .pages
                .iter()
                .map(|(p, s)| (p, sha256(s.as_bytes())))
                .collect::<BTreeMap<_, _>>()
        );
        atomic_write(cwd, &status, &encode(&record)?)?;
        // Close staging handles before the next page, even for large books.
        let mut staged = Vec::new();
        for (path, body) in edition.pages {
            let file = stage_page(cwd, &path, &body).map_err(|e| format!("{path}：{e}"))?;
            staged.push((path, file));
        }
        for (path, file) in staged {
            file.persist(cwd.join(&path))
                .map_err(|e| format!("发布 {path}：{e}"))?;
        }
        record["status"] = json!("completed");
        atomic_write(cwd, &status, &encode(&record)?)
    })();
    if let Err(error) = result {
        record["status"] = json!("failed");
        record["error"] = json!(error);
        let mut message = format!("{error}。修复后重试 {retry}");
        if let Err(e) = atomic_write(cwd, &status, &encode(&record)?) {
            message.push_str(&format!("（无法记录导出状态：{e}）"));
        }
        return Err(message);
    }
    let index = exporters(format).last().ok_or("没有可用导出器")?.index;
    Ok(format!("已导出 {root}/{index}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_navigation_ignores_code_and_rejects_missing_or_cross_format_links() {
        let root = "docs/books/test";
        let md = format!("{root}/README.md");
        let html = format!("{root}/index.html");
        let mut edition = Edition {
            pages: vec![
                (md, "# 书\n````rust\n[x](missing)\n````\n".into()),
                (html, page("书", "<a href=\"index.html\">首页</a>")),
            ],
            ..Default::default()
        };
        assert!(edition.validate(root, Format::Both).is_ok());
        edition.pages[1].1 = page("书", "<a href=\"README.md\">错误格式</a>");
        assert!(edition.validate(root, Format::Both).is_err());
        edition.pages.pop();
        edition.pages[0].1.push_str("[遗失](../test2/README.md)");
        assert!(edition.validate(root, Format::Md).is_err());
    }

    #[test]
    fn missing_outline_records_retry_without_writing_public_pages() {
        let dir = tempfile::tempdir().unwrap();
        assert!(export(dir.path(), "sample html").is_err());
        let raw =
            std::fs::read_to_string(dir.path().join(".latte/code2book/sample/exports/html.json"))
                .unwrap();
        let status: Value = decode(&raw).unwrap();
        assert_eq!(status["status"], "failed");
        assert_eq!(status["retry"], "/book-export sample html");
        assert!(!dir.path().join("docs").exists());
    }
}
