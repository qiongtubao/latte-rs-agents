//! Optional reading links derived from a pinned transfer of control.
//! Primary citations own the endpoints. Supporting excerpts often duplicate
//! the destination in the origin lesson and must never establish ownership.
use super::*;

#[derive(Serialize)]
pub(super) struct ReadingPath<'a> {
    from: &'a str,
    to: &'a str,
    path: &'a str,
    jump: usize,
    label: usize,
    guard: Option<String>,
}

// The nearest direct if arm is context only, not a proof of reachability.
fn guard(node: tree_sitter::Node<'_>, raw: &str) -> Option<String> {
    let parent = node.parent()?;
    let arm = if parent.kind() == "compound_statement" {
        parent
    } else {
        node
    };
    let test = arm.parent()?;
    if test.kind() != "if_statement" || test.child_by_field_name("consequence")? != arm {
        return None;
    }
    let expr = test
        .child_by_field_name("condition")?
        .utf8_text(raw.as_bytes())
        .ok()?;
    (expr.len() <= 300).then(|| format!("if {expr}"))
}

pub(super) fn collect<'a>(cwd: &Path, book: &'a Book) -> Vec<ReadingPath<'a>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for chapter in chapters(book) {
        for a in &chapter.articles {
            let src = &a.source;
            if graph_language(&src.path) == Ok("c") {
                groups
                    .entry((src.path.as_str(), src.symbol.as_str()))
                    .or_default()
                    .push((chapter.key.as_str(), a));
            }
        }
    }
    let mut paths = Vec::new();
    for ((path, _), group) in groups {
        if group.iter().all(|(chapter, _)| *chapter == group[0].0) {
            continue;
        }
        let Ok(raw) = pinned_source_text(cwd, &book.revision, path, MAX_TARGET_SOURCE_BYTES) else {
            continue;
        };
        let Some((sites, tree)) = shared_statements::parse(path, &raw) else {
            continue;
        };
        let mut visited = BTreeSet::new();
        for (_, article) in &group {
            let Some(site) = defining_site(&sites, &article.source) else {
                continue;
            };
            if !visited.insert((site.start, site.end)) {
                continue;
            }
            let Some(body) = site
                .syntax_node(&tree)
                .and_then(|f| f.child_by_field_name("body"))
            else {
                continue;
            };
            if body.has_error() {
                continue;
            }
            let stmts: Vec<_> = body
                .named_children(&mut body.walk())
                .filter(|s| !s.is_extra())
                .collect();
            let owner = |start, end| {
                let mut hits = group.iter().filter(|(_, a)| {
                    let s = &a.source;
                    site.start <= s.start && s.start <= start && end <= s.end && s.end <= site.end
                });
                let first = hits.next()?;
                hits.next().is_none().then_some(*first)
            };
            planning::operation::visit_jumps(&stmts, &raw, |node, label, end| {
                let jump = node.start_position().row + 1;
                let (Some((left, from)), Some((right, to))) =
                    (owner(jump, jump), owner(label, end))
                else {
                    return;
                };
                if left != right {
                    paths.push(ReadingPath {
                        from: &from.key,
                        to: &to.key,
                        path,
                        guard: guard(node, &raw),
                        jump,
                        label,
                    });
                }
            });
        }
    }
    paths.sort_by_key(|r| (r.path, r.jump, r.label));
    paths
}

pub(super) fn append_index(
    cwd: &Path,
    dir: &str,
    book: &Book,
    included: &impl Fn(&str) -> bool,
    md: &mut String,
    html: &mut String,
) {
    let paths = collect(cwd, book);
    if paths.is_empty() {
        return;
    }
    let entries: BTreeMap<_, _> = chapters(book)
        .enumerate()
        .flat_map(|(i, c)| {
            c.articles
                .iter()
                .map(move |a| (a.key.as_str(), (i + 1, &c.key, &a.title)))
        })
        .collect();
    let mut listed = [false; 2];
    let mut seen = BTreeSet::new();
    for pair in paths {
        if !seen.insert((pair.from, pair.to)) {
            continue;
        }
        for (i, is_html) in [false, true].into_iter().enumerate() {
            if is_html && book.format == Format::Md {
                continue;
            }
            let link = |key: &str| {
                let (chapter, folder, title) = entries[key];
                let (m, h) = article_filenames(key);
                let path = format!("chapters/{folder}/{}", if is_html { h } else { m });
                let full = format!("{dir}/{path}");
                if !included(&full) && !cwd.join(&full).is_file() {
                    return None;
                }
                let name = format!("第 {chapter} 章 · {}", escape(title));
                Some(if is_html {
                    format!(r#"<a href="{path}">{name}</a>"#)
                } else {
                    format!("[{name}]({path})")
                })
            };
            let (Some(start), Some(end)) = (link(pair.from), link(pair.to)) else {
                continue;
            };
            if is_html {
                if !listed[i] {
                    html.push_str("<h2>跨章连读</h2><ul>");
                }
                let _ = write!(
                    html,
                    "<li>{start} → {end} <small>（第 {} 行跳到第 {} 行）</small></li>",
                    pair.jump, pair.label
                );
            } else {
                if !listed[i] {
                    md.push_str("\n## 跨章连读\n\n");
                }
                let _ = writeln!(
                    md,
                    "- {start} → {end}（第 {} 行跳到第 {} 行）",
                    pair.jump, pair.label
                );
            }
            listed[i] = true;
        }
    }
    if listed[1] {
        html.push_str("</ul>");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jump_pairs_use_pinned_primary_owners_and_only_published_links() {
        let (repo, _) = super::super::outline_repair_tests::pinned_c_fixture();
        let cwd = repo.path();
        let raw = "int ask(int n) {\n if(n<0) goto bad;\n if(n>9) goto bad;\n return n;\nbad:\n return -1;\n}\n";
        std::fs::write(cwd.join("src/a.c"), raw).unwrap();
        git(cwd, &["add", "src/a.c"]).unwrap();
        git(
            cwd,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "jump",
            ],
        )
        .unwrap();
        let revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        std::fs::write(cwd.join("src/a.c"), "int ask(int n) {return n;}").unwrap();
        let article = |id: &str, start: usize, end: usize| {
            json!({"key":id,"title":id,"question":"结果是什么？",
            "source":{"path":"src/a.c","symbol":"ask","start":start,"end":end}})
        };
        let mut book: Book = decode(&json!({"schema_version":1,"format":"both","revision":revision.trim(),
            "outline":{"title":"书","promise":"目标","parts":[{"title":"开始","goal":"读源码","chapters":[
                {"key":"first","title":"条件","goal":"观察","articles":[article("start",1,4)]},
                {"key":"last","title":"结果","goal":"核对","articles":[article("end",5,6)]}
            ]}]}}).to_string()).unwrap();
        let before = json!(book);
        let pairs = collect(cwd, &book);
        assert_eq!(
            pairs.iter().map(|p| (p.jump, p.label)).collect::<Vec<_>>(),
            [(2, 5), (3, 5)]
        );
        assert_eq!(pairs[0].guard.as_deref(), Some("if (n<0)"));
        let (mut md, mut html) = (String::new(), String::new());
        append_index(
            cwd,
            "dir",
            &book,
            &|p| p.contains("/first/"),
            &mut md,
            &mut html,
        );
        assert!(md.is_empty() && html.is_empty());
        append_index(cwd, "dir", &book, &|_| true, &mut md, &mut html);
        assert_eq!(md.matches("chapters/last/end.md").count(), 1);
        assert_eq!(html.matches("chapters/first/start.html").count(), 1);
        assert_eq!(json!(book), before);
        let chapters = &mut book.outline.parts[0].chapters;
        let copy = chapters[1].articles[0].clone();
        chapters[0].articles[0]
            .supporting_sources
            .push(copy.source.clone());
        assert_eq!(collect(cwd, &book).len(), 2);
        book.outline.parts[0].chapters[1].articles.push(copy);
        assert!(collect(cwd, &book).is_empty());
        book.outline.parts[0].chapters[1].articles.clear();
        assert!(collect(cwd, &book).is_empty());
    }
}
