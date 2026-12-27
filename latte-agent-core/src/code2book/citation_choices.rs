//! Named excerpts exist only in the planner's prompt and rejected candidate.
//! Accepted plans and all downstream checks use ordinary pinned Sources.
use super::*;

pub(crate) const GUIDE: &str = r#"
每个定义的 cite_ranges 列出可用片段。source 和 supporting_sources 的每一项可以只复制片段的 cite 字符串，例如 {"cite":"main"}。对照 calls 和 call_context 选择片段。没有合适的候选时才填写精确路径、符号与行号。"#;

fn qualified(name: &str, path: &str, start: usize, end: usize) -> String {
    format!("{name}@{path}:{start}-{end}")
}

// In call order, cover the visible call sites with room for their guards.
// Keep entry and return windows even for a long leaf without outgoing calls.
fn windows(start: usize, end: usize, calls: &Value) -> Vec<(usize, usize)> {
    if start == 0 || end < start {
        return vec![];
    }
    if end - start < MAX_EXCERPT {
        return vec![(start, end)];
    }
    let last = end - (MAX_EXCERPT - 1);
    let first_end = start + (MAX_EXCERPT - 1);
    let mut ranges = vec![(start, first_end)];
    // The graph orders calls by route priority. Sort by location before
    // packing so adjacent calls share a window, independent of ranking.
    let mut anchors: BTreeSet<_> = calls
        .as_array()
        .into_iter()
        .flatten()
        .take(planning::MAX_CALLS_PER_DEFINITION)
        .filter_map(|call| usize::try_from(call[0].as_u64()?).ok())
        .filter(|&line| first_end < line && line < last)
        .collect();
    while let Some(first) = anchors.pop_first() {
        let mut final_line = first;
        while let Some(&line) = anchors.first().filter(|&&n| n - first < MAX_EXCERPT) {
            final_line = line;
            anchors.pop_first();
        }
        let padding = (MAX_EXCERPT - (final_line - first)) / 2;
        let a = first - padding;
        ranges.push((a, a + (MAX_EXCERPT - 1)));
    }
    ranges.push((last, end));
    ranges
}

// Always rebuild this view, including on resume. Do not trust a saved ID,
// store aliases in published artifacts, or change the shared survey digest.
pub(super) fn prepare(survey: &mut Survey) -> Vec<(String, Source)> {
    // Count before applying the prompt budget: a hidden overload must
    // never make a bare symbol look unique.
    let mut counts = BTreeMap::<String, usize>::new();
    for file in survey.files.values() {
        for def in file["result"]["definitions"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(name) = def["symbol"].as_str() {
                *counts.entry(name.into()).or_default() += 1;
            }
        }
    }
    let mut choices = Vec::new();
    let mut remaining = planning::MAX_ROUTE_DEFINITIONS;
    for (path, file) in &mut survey.files {
        let Some(defs) = file
            .pointer_mut("/result/definitions")
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for d in defs {
            let Some(obj) = d.as_object_mut() else {
                continue;
            };
            obj.remove("cite_ranges");
            if remaining == 0 || d["path"] != *path {
                continue;
            }
            let Some(name) = d["symbol"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let line = |key: &str| d[key].as_u64().and_then(|v| usize::try_from(v).ok());
            let (Some(first), Some(last)) = (line("start"), line("end")) else {
                continue;
            };
            let mut ids = Vec::new();
            let ranges = windows(first, last, &d["calls"]);
            let unique = identifier(name) && counts.get(name) == Some(&1);
            let whole = ranges.len() == 1;
            for (start, end) in ranges {
                let id = match (unique, whole) {
                    (true, true) => name.to_owned(),
                    (true, false) => format!("{name}@{start}-{end}"),
                    _ => qualified(name, path, start, end),
                };
                ids.push(json!({"cite":id,"start":start,"end":end}));
                choices.push((
                    id,
                    Source {
                        path: path.clone(),
                        symbol: name.into(),
                        start,
                        end,
                        definition: None,
                    },
                ));
            }
            if !ids.is_empty() {
                d["cite_ranges"] = json!(ids);
                remaining -= 1;
            }
        }
    }
    choices
}

// Plan input may name an entire definition. Resolve that shorthand only
// when both the survey and the syntax tree agree on its exact boundaries.
fn definition_excerpts(
    cwd: &Path,
    survey: &Survey,
    source: &Source,
    names: &BTreeSet<&str>,
) -> Option<Vec<Source>> {
    let span = indexed_definition(survey, source)?;
    if (span.start, span.end) != (source.start, source.end) {
        return None;
    }
    let raw = source_text(cwd, &survey.revision, &source.path).ok()?;
    let sites = symbols::index(graph_language(&source.path).ok()?, &raw).ok()?;
    let owner = defining_site(&sites, source)?;
    if (owner.start, owner.end) != (source.start, source.end) {
        return None;
    }
    let mut anchors: Vec<_> = sites
        .iter()
        .filter(|s| owner.contains_call(s) && names.contains(s.name.as_str()))
        .map(|s| (s.start, s.end))
        .collect();
    anchors.sort_unstable();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    if anchors.is_empty() {
        // With no named call, keep every line or leave the citation for
        // correction. Never take just the first page of a long definition.
        for start in (span.start..=span.end).step_by(MAX_EXCERPT) {
            if ranges.len() > MAX_SUPPORTING_SOURCES {
                return None;
            }
            ranges.push((start, (start + MAX_EXCERPT - 1).min(span.end)));
        }
    } else {
        for (start, end) in anchors {
            if end - start >= MAX_EXCERPT {
                return None;
            }
            if let Some((lo, hi)) = ranges.last_mut() {
                if end - *lo < MAX_EXCERPT {
                    *hi = (*hi).max(end);
                    continue;
                }
            }
            if ranges.len() > MAX_SUPPORTING_SOURCES {
                return None;
            }
            ranges.push((start, end));
        }
        for (start, end) in &mut ranges {
            let padding = (MAX_EXCERPT - (*end - *start)) / 2;
            *start = start
                .saturating_sub(padding)
                .clamp(span.start, span.end + 1 - MAX_EXCERPT);
            *end = *start + MAX_EXCERPT - 1;
        }
    }
    Some(
        ranges
            .into_iter()
            .map(|(start, end)| Source {
                start,
                end,
                definition: None,
                ..source.clone()
            })
            .collect(),
    )
}

// Keep original row and source offsets for diagnostics if any proposed
// citation fails. Stage the complete article before changing its ordering.
pub(super) fn normalize_plan_sources(
    cwd: &Path,
    survey: &Survey,
    article: &mut Article,
    inventory: &EvidenceInventory,
    checked: &mut CheckedCitations,
) {
    if article.supporting_sources.len() > MAX_SUPPORTING_SOURCES {
        return;
    }
    let sources = || std::iter::once(&article.source).chain(&article.supporting_sources);
    let mut names = planning::tokens(&article.question);
    names.extend(sources().map(|s| s.symbol.as_str()));
    let mut unique = BTreeSet::new();
    let mut candidate = Vec::new();
    for source in sources() {
        let spans = if source.end.saturating_sub(source.start) >= MAX_EXCERPT {
            // Partial ranges are explicit selections. Preserve every line
            // and commit only if the entire article still fits and verifies.
            definition_excerpts(cwd, survey, source, &names).unwrap_or_else(|| {
                supporting_windows(cwd, survey, source.clone(), MAX_SUPPORTING_SOURCES + 1)
            })
        } else {
            vec![source.clone()]
        };
        for s in spans {
            if unique.insert((s.path.clone(), s.symbol.clone(), s.start, s.end)) {
                candidate.push(s);
            }
        }
    }
    if candidate.len() > MAX_SUPPORTING_SOURCES + 1 || candidate.iter().eq(sources()) {
        return;
    }
    for source in &mut candidate {
        if checked_article_source(cwd, survey, inventory, &article.key, source).is_err() {
            return;
        }
        checked.insert((article.key.clone(), source.clone()), source.clone());
    }
    article.source = candidate.remove(0);
    article.supporting_sources = candidate;
}

// Keep diagnostics short so a batch of overlong citations can be repaired
// together. Never pick a replacement on behalf of the author.
pub(super) fn range_hint(survey: &Survey, source: &Source) -> Option<String> {
    let length = source.end.checked_sub(source.start)?.checked_add(1)?;
    if length <= MAX_EXCERPT {
        return None;
    }
    let definitions = survey.files.get(&source.path)?["result"]["definitions"].as_array()?;
    let mut matches = definitions.iter().filter(|d| {
        d["symbol"] == source.symbol
            && d["start"].as_u64().is_some_and(|n| n <= source.end as u64)
            && d["end"].as_u64().is_some_and(|n| n >= source.start as u64)
    });
    let def = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let ranges = def["cite_ranges"].as_array()?;
    let ids = ranges
        .iter()
        .filter_map(|row| row["cite"].as_str())
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return None;
    }
    Some(format!(
        "{} 提交 {length} 行，最多 {MAX_EXCERPT} 行。按分支选择 cite 标识 {}",
        source.symbol,
        ids.join(",")
    ))
}

// A planner can supply an ordered list instead of spelling out the
// primary and supporting excerpts. Resolve every ID against this survey
// before publishing any change. Never split a path or a symbol across IDs.
pub(super) fn expand_list(item: &mut Value, choices: &[(String, Source)]) -> Result<(), String> {
    let Some(ids) = item.pointer("/source/cite").and_then(Value::as_array) else {
        return Ok(());
    };
    if ids.is_empty()
        || ids.len() > MAX_SUPPORTING_SOURCES + 1
        || item["source"].as_object().is_none_or(|o| o.len() != 1)
    {
        return Err("引用列表需要一个主引用和至多三个辅助引用，不能混用定位字段".into());
    }
    let mut resolved = Vec::new();
    for id in ids {
        let mut source = json!({"cite":id});
        expand(&mut source, choices)?;
        if resolved.contains(&source) {
            return Err("引用列表的标识重复".into());
        }
        resolved.push(source);
    }
    let primary = resolved.remove(0);
    if let Some(existing) = item.get("supporting_sources") {
        let existing = existing.as_array().ok_or("辅助引用必须是数组")?;
        if existing.len() + resolved.len() > MAX_SUPPORTING_SOURCES {
            return Err("辅助引用超过数量限制".into());
        }
        resolved.extend(existing.iter().cloned());
    }
    item["source"] = primary;
    item["supporting_sources"] = Value::Array(resolved);
    Ok(())
}

pub(super) fn expand(value: &mut Value, choices: &[(String, Source)]) -> Result<(), String> {
    let Some(id) = value.get("cite") else {
        return Ok(());
    };
    // Numeric indexes and call-site line numbers are indistinguishable.
    // A compact label and its fully qualified spelling identify the same
    // pinned range. Compare both in one pass so collisions stay ambiguous.
    let mut matches = choices.iter().filter(|(label, source)| {
        id.as_str().is_some_and(|s| {
            s == label || (s.contains('@')
                && s.starts_with(&source.symbol)
                && s == qualified(&source.symbol, &source.path, source.start, source.end))
        })
    });
    let Some((_, source)) = matches.next().filter(|_| matches.next().is_none()) else {
        let options: Vec<_> = choices.iter().take(8).map(|(label, _)| label).collect();
        return Err(format!(
            "cite {id} 未唯一匹配本次 cite_ranges，候选标识示例 {}",
            json!(options)
        ));
    };
    // Redundant metadata must agree exactly with the selected pinned range.
    // Never use it to override the graph or silently select a different site.
    for (field, actual) in value.as_object().unwrap() {
        let matches = match field.as_str() {
            "cite" => true,
            "path" => actual == &source.path,
            "symbol" => actual == &source.symbol,
            "start" => actual.as_u64() == Some(source.start as u64),
            "end" => actual.as_u64() == Some(source.end as u64),
            _ => false,
        };
        if !matches {
            return Err(format!(
                "cite {id} 与 {field} 不匹配，请核对本次 cite_ranges"
            ));
        }
    }
    *value = json!(source);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_plan_excerpts_are_bounded_atomic_and_replayable() {
        let repo = tempfile::tempdir().unwrap();
        let cwd = repo.path();
        git(cwd, &["init", "-q"]).unwrap();
        let path = cwd.join("source.rs");
        let body = format!(
            "fn process() {{\n{}    flush(\n        1,\n    );\n{}    flush(2);\n}}\n",
            "    tick();\n".repeat(26),
            "    tick();\n".repeat(26)
        );
        std::fs::write(&path, &body).unwrap();
        git(cwd, &["add", "source.rs"]).unwrap();
        git(
            cwd,
            &[
                "-c",
                "user.name=Book",
                "-c",
                "user.email=book@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-qm",
                "Snapshot",
            ],
        )
        .unwrap();
        std::fs::write(path, "fn process() {}").unwrap();
        let revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        let end = body.lines().count();
        let definition = json!({"path":"source.rs","symbol":"process","start":1,"end":end});
        let survey: Survey = serde_json::from_value(
            json!({"revision":revision.trim(),"format":"md","topic":"test",
            "files":{"source.rs":{"result":{"definitions":[definition]}}}}),
        )
        .unwrap();
        let raw = json!({"key":"open","title":"检查调用","question":"何时执行 flush？",
            "source":definition,"supporting_sources":[definition]});
        let run = |article: &mut Article| {
            normalize_plan_sources(
                cwd,
                &survey,
                article,
                &EvidenceInventory::default(),
                &mut CheckedCitations::default(),
            );
        };
        let mut a: Article = serde_json::from_value(raw.clone()).unwrap();
        run(&mut a);
        assert!(a.source.start <= 28 && a.source.end >= 30);
        assert_eq!(a.supporting_sources.len(), 1);
        assert!(a.supporting_sources[0].end >= end - 1);
        let once = json!(a);
        run(&mut a);
        assert_eq!(json!(a), once);
        let mut fallback: Article = serde_json::from_value(raw.clone()).unwrap();
        fallback.question = "flush_other 的行为？".into();
        run(&mut fallback);
        let lines: Vec<_> = std::iter::once(&fallback.source)
            .chain(&fallback.supporting_sources)
            .flat_map(|s| {
                assert!(s.end - s.start < MAX_EXCERPT);
                s.start..=s.end
            })
            .collect();
        assert_eq!(lines, (1..=end).collect::<Vec<_>>());
        let mut selected: Article = serde_json::from_value(raw.clone()).unwrap();
        selected.supporting_sources.clear();
        selected.source.start = 7;
        selected.source.end = 47;
        run(&mut selected);
        assert_eq!((selected.source.start, selected.source.end), (7, 30));
        assert_eq!(selected.supporting_sources.len(), 1);
        assert_eq!(
            (
                selected.supporting_sources[0].start,
                selected.supporting_sources[0].end
            ),
            (31, 47)
        );
        let once = json!(selected);
        run(&mut selected);
        assert_eq!(json!(selected), once);

        let mut partial: Article = serde_json::from_value(raw).unwrap();
        partial.source.start = 2;
        let before = json!(partial);
        run(&mut partial);
        assert_eq!(json!(partial), before);
        let mut full = fallback;
        full.source.end = end;
        full.supporting_sources[0].start = 3;
        full.supporting_sources[0].end = 4;
        full.supporting_sources[1].start = 6;
        full.supporting_sources[1].end = 7;
        let before = json!(full);
        run(&mut full);
        assert_eq!(json!(full), before);
    }

    #[test]
    fn bounded_windows_cover_visible_calls_and_definition_edges() {
        let calls = json!([
            [50, "hit"],
            [51, "exit"],
            [98, "fallback"],
            [120, "outside"]
        ]);
        let ranges = windows(10, 100, &calls);
        assert_eq!(ranges, vec![(10, 33), (39, 62), (77, 100)]);
        assert!(ranges.iter().all(|(a, b)| b - a < MAX_EXCERPT));
        assert_eq!(windows(9, 32, &calls), vec![(9, 32)]);
        let calls = json!([
            [326, "easy"],
            [331, "alloc"],
            [299, "init"],
            [284, "index"],
            [291, "ctx"]
        ]);
        let ranges = windows(257, 338, &calls);
        assert_eq!(ranges.len(), 3);
        assert!(ranges[1].0 <= 284 && ranges[1].1 >= 299);
        assert_eq!(ranges[2], (315, 338));
        assert!(windows(0, 40, &calls).is_empty());
        assert!(windows(20, 19, &calls).is_empty());
        assert_eq!(windows(usize::MAX - 24, usize::MAX, &Value::Null).len(), 2);
    }

    #[test]
    fn symbols_survive_reordering_and_never_resolve_an_ambiguous_line_number() {
        let mut survey: Survey = serde_json::from_value(json!({
            "revision":"abc","format":"md","topic":"test","files":{
                "a.c":{"result":{"definitions":[
                    {"path":"a.c","symbol":"start","start":1,"end":6,"calls":[[3,"check"]]},
                    {"path":"a.c","symbol":"check","start":8,"end":13}
                ]}},
                "b.c":{"result":{"definitions":[
                    {"path":"b.c","symbol":"check","start":8,"end":13}
                ]}}
            }
        }))
        .unwrap();
        for _ in 0..2 {
            let choices = prepare(&mut survey);
            for (id, path, start) in [
                ("start", "a.c", 1),
                ("start@a.c:1-6", "a.c", 1),
                ("check@a.c:8-13", "a.c", 8),
                ("check@b.c:8-13", "b.c", 8),
            ] {
                let mut reference = json!({"cite":id});
                expand(&mut reference, &choices).unwrap();
                assert_eq!(reference["path"], path);
                assert_eq!(reference["start"], start);
            }
            for id in ["start@b.c:1-6", "start@a.c:1-5", "start@1-6"] {
                assert!(expand(&mut json!({"cite":id}), &choices).is_err());
            }
            let mut list = json!({"source":{"cite":["start","start@a.c:1-6"]}});
            assert!(expand_list(&mut list, &choices).is_err());
            let mut conflict = json!({"cite":"start@a.c:1-6","path":"b.c"});
            assert!(expand(&mut conflict, &choices).is_err());
            for id in [json!("check"), json!(3), json!("3"), json!(0), json!(18)] {
                assert!(expand(&mut json!({"cite":id}), &choices).is_err());
            }
            survey.files.get_mut("a.c").unwrap()["result"]["definitions"]
                .as_array_mut()
                .unwrap()
                .reverse();
        }
    }

    #[test]
    fn aliases_are_rebuilt_from_the_graph_and_resolved_before_checkpointing() {
        let mut survey=json!({"revision":"abc","format":"md","topic":"test","files":{
            "a.c":{"result":{"definitions":[
                {"path":"a.c","symbol":"entry","start":10,"end":100,"calls":[[50,"hit"]],"cite_ranges":[[99,400,500]]},
                {"path":"a.c","symbol":"hit","start":104,"end":108}
            ]}}
        }}).to_string();
        let decode_plan = records::planner(&mut survey).unwrap();
        let view = survey.clone();
        let replay = records::planner(&mut survey).unwrap();
        assert_eq!(view, survey);
        let mut rows = vec![
            json!({"record":"plan","title":"分配","promise":"跟踪请求"}),
            json!({"record":"part","title":"开始","goal":"验证过程"}),
            json!({"record":"chapter","key":"one","title":"入口","goal":"理解调用"}),
            json!({"record":"article","key":"first","title":"入口","question":"调用谁","source":{"cite":"entry@38-61"},"supporting_sources":[{"cite":"hit"}],"stages":["entry","branch"]}),
            json!({"record":"article","key":"second","title":"返回","question":"何时返回","source":{"path":"a.c","symbol":"entry","start":90,"end":99},"stages":["state","result"]}),
            json!({"record":"end"}),
        ];
        let plan = decode_plan(&rows).unwrap();
        assert_eq!(replay(&rows).unwrap(), plan);
        let mut listed = rows.clone();
        listed[3]["source"] = json!({"cite":["entry@38-61","hit"]});
        listed[3]
            .as_object_mut()
            .unwrap()
            .remove("supporting_sources");
        assert_eq!(decode_plan(&listed).unwrap(), plan);
        for bad in [
            json!({"cite":[]}),
            json!({"cite":["entry@38-61","missing"]}),
            json!({"cite":["entry@38-61","entry@38-61"]}),
            json!({"cite":["entry@38-61","hit"],"path":"a.c"}),
            json!({"cite":[1,2,3,4,5]}),
        ] {
            listed[3]["source"] = bad;
            assert!(decode_plan(&listed).is_err());
        }
        let item = &plan["_outline_plan"]["outline"]["parts"][0]["chapters"][0]["articles"][0];
        assert_eq!(
            item["source"],
            json!({"path":"a.c","symbol":"entry","start":38,"end":61})
        );
        assert_eq!(item["supporting_sources"][0]["symbol"], "hit");
        assert!(!plan.to_string().contains("cite"));
        assert!(records::decoder(&survey).unwrap()(&rows).is_err());
        rows[3]["source"] =
            json!({"cite":"entry@38-61","path":"a.c","symbol":"entry","start":38,"end":61});
        assert_eq!(decode_plan(&rows).unwrap(), plan);
        assert!(view.contains(r#""cite":"entry@38-61""#));
        for invalid in [
            json!({"cite":"entry@38-61","path":"b.c"}),
            json!({"cite":"entry@38-61","symbol":"other"}),
            json!({"cite":"entry@38-61","definition":{}}),
            json!({"cite":"entry"}),
            json!({"cite":2}),
            json!({"cite":"2"}),
            json!({"cite":50}),
            json!({"cite":99}),
            json!({"cite":0}),
            json!({"cite":"01"}),
            json!({"cite":" 1"}),
            json!({"cite":"+1"}),
            json!({"cite":"1.0"}),
            json!({"cite":"99"}),
            json!({"cite":1,"end":500}),
        ] {
            rows[3]["source"] = invalid;
            assert!(
                decode_plan(&rows)
                    .unwrap_err()
                    .message
                    .contains("/records/3 source")
            );
        }
    }
}
