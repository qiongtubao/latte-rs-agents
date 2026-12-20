//! Numbered excerpts exist only in the planner's prompt and rejected candidate.
//! Accepted plans and all downstream checks use ordinary pinned Sources.
use super::*;

pub(crate) const GUIDE: &str = r#"
优先按图谱选择引用。每个定义的 cite_ranges 每项为 [编号,起始行,结束行]。对照 calls 和 call_context，选择能证明本篇问题的片段。source 和 supporting_sources 的每一项可只写 {"cite":编号}，编号只能取自本次调查，不能同时写其他字段。不要把定义的完整跨度当作片段。没有合适的候选时才按前述格式填写精确路径、符号与行号。"#;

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
pub(super) fn prepare(survey: &mut Survey) -> Vec<Source> {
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
            for (start, end) in windows(first, last, &d["calls"]) {
                choices.push(Source {
                    path: path.clone(),
                    symbol: name.into(),
                    start,
                    end,
                    definition: None,
                });
                ids.push([choices.len(), start, end]);
            }
            if !ids.is_empty() {
                d["cite_ranges"] = json!(ids);
                remaining -= 1;
            }
        }
    }
    choices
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
        .filter_map(|row| row[0].as_u64())
        .map(|n| n.to_string())
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return None;
    }
    Some(format!("{} 提交 {length} 行，最多 {MAX_EXCERPT} 行。按分支选择 cite 编号 {}，只写 {{\"cite\":编号}}",source.symbol,ids.join(",")))
}

pub(super) fn expand(value: &mut Value, choices: &[Source]) -> Result<(), String> {
    let Some(id) = value.get("cite") else {
        return Ok(());
    };
    let source = id
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .and_then(|n| n.checked_sub(1).and_then(|i| choices.get(i)));
    let Some(source) = source else {
        return Err("引用只能填写本次 cite_ranges 的有效整数编号".into());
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
            return Err(format!("cite {id} 与 {field} 不匹配，请核对本次 cite_ranges"));
        }
    }
    *value = json!(source);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
            json!({"record":"article","key":"first","title":"入口","question":"调用谁","source":{"cite":2},"supporting_sources":[{"cite":4}],"stages":["entry","branch"]}),
            json!({"record":"article","key":"second","title":"返回","question":"何时返回","source":{"path":"a.c","symbol":"entry","start":90,"end":99},"stages":["state","result"]}),
            json!({"record":"end"}),
        ];
        let plan = decode_plan(&rows).unwrap();
        assert_eq!(replay(&rows).unwrap(), plan);
        let item = &plan["_outline_plan"]["outline"]["parts"][0]["chapters"][0]["articles"][0];
        assert_eq!(
            item["source"],
            json!({"path":"a.c","symbol":"entry","start":38,"end":61})
        );
        assert_eq!(item["supporting_sources"][0]["symbol"], "hit");
        assert!(!plan.to_string().contains("cite"));
        assert!(records::decoder(&survey).unwrap()(&rows).is_err());
        rows[3]["source"] = json!({"cite":2,"path":"a.c","symbol":"entry","start":38,"end":61});
        assert_eq!(decode_plan(&rows).unwrap(), plan);
        for invalid in [
            json!({"cite":2,"path":"b.c"}),
            json!({"cite":2,"symbol":"other"}),
            json!({"cite":2,"definition":{}}),
            json!({"cite":99}),
            json!({"cite":0}),
            json!({"cite":"1"}),
            json!({"cite":1,"end":500}),
        ] {
            rows[3]["source"] = invalid;
            assert!(decode_plan(&rows)
                .unwrap_err()
                .message
                .contains("/records/3 source"));
        }
    }
}
