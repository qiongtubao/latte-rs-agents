//! Reuse adjacent pinned excerpts and prefetch complete, bounded definitions.
use super::*;

// Within one draft the normalized request is its own replay-stable key.
type Pending = BTreeSet<EvidenceRequest>;

pub(super) fn summary(pending: &Pending) -> PendingEvidence {
    let mut result = PendingEvidence::new();
    for request in pending {
        let symbols = result.entry(request.article.clone()).or_default();
        if symbols.last() != Some(&request.symbol) {
            symbols.push(request.symbol.clone());
        }
    }
    result
}

pub(super) fn restore_pending(
    details: Option<&Value>,
    legacy: Option<&Value>,
) -> Result<Pending, String> {
    let symbols: PendingEvidence = legacy
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    if let Some(details) = details {
        let pending = serde_json::from_value(details.clone()).map_err(|error| error.to_string())?;
        if summary(&pending) != symbols {
            return Err("补证检查点中的待办请求与符号摘要不一致，请重新取证".into());
        }
        return Ok(pending);
    }
    // Older checkpoints retained only article and symbol. History also
    // contains successful lookups, so it cannot identify the failed ranges.
    let mut pending = Pending::new();
    for (article, names) in symbols {
        for symbol in names {
            pending.insert(EvidenceRequest {
                article: article.clone(),
                symbol,
                path: None,
                lines: None,
                anchor: None,
            });
        }
    }
    Ok(pending)
}

impl EvidenceRequest {
    fn unqualified(&self) -> bool {
        self.path.is_none() && self.lines.is_none() && self.anchor.is_none()
    }
}

impl OutlineReview {
    pub(super) fn apply_withdrawals(&self, pending: &mut Pending) -> Result<(), String> {
        // Resolve against the original set so list order cannot turn an
        // ambiguous withdrawal into a unique match.
        let mut removed = BTreeSet::new();
        for withdrawal in &self.withdraw {
            let item = &withdrawal.request();
            let shorthand = item.unqualified() && !pending.contains(item);
            let mut candidates = pending.iter().filter(|r| {
                r.article == item.article && r.symbol == item.symbol && (shorthand || *r == item)
            });
            let Some(found) = candidates.next() else {
                return Err(format!(
                    "{} 的 {} 不在当前草稿待补证清单中",
                    item.article, item.symbol
                ));
            };
            if candidates.next().is_some()
                || !removed.insert(found.clone())
                || self.requests.contains(found)
                || (item.unqualified()
                    && self
                        .requests
                        .iter()
                        .any(|r| r.article == item.article && r.symbol == item.symbol))
            {
                return Err("withdraw 请逐项复制 $supplement_pending 的定位字段，不能重复、含糊或同时重提同一请求".into());
            }
        }
        pending.retain(|r| !removed.contains(r));
        Ok(())
    }
}

// Storage windows are not syntax boundaries. Join only adjacent verified
// ranges in the same definition; never inspect a call across a missing line.
fn joined_root(mut root: Source, entries: &[Value]) -> Source {
    let ranges = matching_ranges(entries, &root.path, &root.symbol, root.definition.as_ref());
    for &(lo, hi) in ranges.iter().rev() {
        if hi.saturating_add(1) >= root.start {
            root.start = root.start.min(lo);
        }
    }
    for (lo, hi) in ranges {
        if lo > root.end.saturating_add(1) {
            break;
        }
        root.end = root.end.max(hi);
    }
    root
}

// The main citation and supporting excerpts are already visible to this
// article. Do not spend the draft's neighbor budget showing them again.
fn already_shown(entry: &Value, source: &Source) -> bool {
    let supporting = entry["supporting_evidence"]
        .as_array()
        .into_iter()
        .flatten();
    std::iter::once(entry).chain(supporting).any(|snippet| {
        let s = &snippet["source"];
        s["path"] == source.path
            && s["symbol"] == source.symbol
            && s["start"]
                .as_u64()
                .is_some_and(|lo| lo <= source.start as u64)
            && s["end"].as_u64().is_some_and(|hi| hi >= source.end as u64)
    })
}

// Spend the shared budget on direct calls across all requests before
// considering a second hop. No speculative repository-wide lookups.
pub(super) fn prefetch_neighbors(
    cwd: &Path,
    revision: &str,
    roots: Vec<(String, Source)>,
    evidence: &BTreeMap<String, Value>,
    snippets: &mut serde_json::Map<String, Value>,
    remaining: &mut usize,
) {
    let mut seen = BTreeSet::new();
    let mut level = Vec::new();
    for (article, root) in roots {
        let Some(entries) = snippets.get(&article).and_then(Value::as_array) else {
            continue;
        };
        let key = (article, joined_root(root, entries));
        if seen.insert(key.clone()) {
            level.push(key);
        }
    }
    for depth in 0..2 {
        let mut cached = None;
        for (article, root) in std::mem::take(&mut level) {
            if *remaining == 0 {
                return;
            }
            let Some(entries) = snippets.get_mut(&article).and_then(Value::as_array_mut) else {
                continue;
            };
            if !matches!(&cached, Some((path, _, _)) if path == &root.path) {
                let Ok(raw) =
                    pinned_source_text(cwd, revision, &root.path, MAX_TARGET_SOURCE_BYTES)
                else {
                    continue;
                };
                let Ok(sites) = symbols::index("c", &raw) else {
                    continue;
                };
                cached = Some((root.path.clone(), raw, sites));
            }
            let Some((_, raw, sites)) = &cached else {
                continue;
            };
            let mut names = HashSet::from([root.symbol.as_str()]);
            for call in sites
                .iter()
                .filter(|s| s.kind == Kind::Call && root.start <= s.start && s.end <= root.end)
            {
                if !identifier(&call.name) || !names.insert(&call.name) {
                    continue;
                }
                if names.len() > 24 {
                    break;
                }
                let mut defs = sites
                    .iter()
                    .filter(|s| s.kind == Kind::Definition && s.name == call.name);
                let Some(def) = defs.next() else { continue };
                if defs.next().is_some() || def.end - def.start >= 2 * MAX_EXCERPT {
                    continue;
                }
                let source = Source {
                    path: root.path.clone(),
                    symbol: def.name.clone(),
                    start: def.start,
                    end: def.end,
                    definition: Some(Definition {
                        start: def.start,
                        end: def.end,
                    }),
                };
                if evidence
                    .get(&article)
                    .is_some_and(|entry| already_shown(entry, &source))
                {
                    continue;
                }
                if entries.iter().any(|e| {
                    e["source"]["path"] == source.path
                        && e["source"]["symbol"] == source.symbol
                        && e["source"]["definition"] == json!(source.definition)
                }) {
                    continue;
                }
                if append_windows(raw, source.clone(), entries, remaining).unwrap_or(false)
                    && depth == 0
                {
                    level.push((article.clone(), source));
                }
            }
        }
    }
}

fn matching_ranges(
    entries: &[Value],
    path: &str,
    symbol: &str,
    span: Option<&Definition>,
) -> Vec<(usize, usize)> {
    let mut ranges: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            let s = &entry["source"];
            if s["path"] != path
                || s["symbol"] != symbol
                || span.is_some_and(|d| s["definition"] != json!(d))
            {
                return None;
            }
            Some((s["start"].as_u64()? as usize, s["end"].as_u64()? as usize))
        })
        .collect();
    ranges.sort_unstable();
    ranges
}

fn contiguous_end(
    entries: &[Value],
    path: &str,
    symbol: &str,
    start: usize,
    span: Option<&Definition>,
) -> usize {
    let ranges = matching_ranges(entries, path, symbol, span);
    let mut through = start.saturating_sub(1);
    for (lo, hi) in ranges {
        if lo > through.saturating_add(1) {
            break;
        }
        through = through.max(hi);
    }
    through
}

pub(super) fn covered_request(request: &EvidenceRequest, snippets: &Value) -> bool {
    let Some(path) = request.path.as_deref() else {
        return false;
    };
    let Some(entries) = snippets.get(&request.article).and_then(Value::as_array) else {
        return false;
    };
    if request.anchor.is_some() {
        return false;
    }
    if let Some(lines) = &request.lines {
        return contiguous_end(entries, path, &request.symbol, lines.start, None) >= lines.end;
    }
    // A reference or a single body window cannot stand in for a definition.
    entries.iter().any(|entry| {
        let source = &entry["source"];
        if source["path"] != path || source["symbol"] != request.symbol {
            return false;
        }
        let Ok(span) = serde_json::from_value::<Definition>(source["definition"].clone()) else {
            return false;
        };
        span.start > 0
            && span.end >= span.start
            && contiguous_end(entries, path, &request.symbol, span.start, Some(&span)) >= span.end
    })
}

// Commit all missing windows together. Never retain a partial speculative
// definition on a failed verification or a byte-budget miss.
pub(super) fn append_windows(
    raw: &str,
    mut source: Source,
    entries: &mut Vec<Value>,
    remaining: &mut usize,
) -> Result<bool, String> {
    let end = source.end;
    let mut batch = Vec::new();
    let mut available = *remaining;
    while source.start <= end {
        source.end = end.min(source.start + MAX_EXCERPT - 1);
        let code = excerpt_from_text(raw, &source)?;
        let kind = evidence_kind(raw, &source)?;
        let snippet = json!({"source": source, "code": code, "kind":kind});
        let Some(left) = available.checked_sub(compact(&snippet)?.len() + 1) else {
            return Ok(false);
        };
        available = left;
        batch.push(snippet);
        source.start = source.end + 1;
    }
    entries.extend(batch);
    *remaining = available;
    Ok(true)
}

// Two explicitly requested windows at the start of one definition are a
// strong signal to include its short tail. Never widen a lone line lookup.
pub(super) fn complete_prefix(
    cwd: &Path,
    revision: &str,
    source: &Source,
    entries: &mut Vec<Value>,
    remaining: &mut usize,
) -> Result<(), String> {
    let Some(span) = &source.definition else {
        return Ok(());
    };
    if *remaining == 0 || span.end - span.start >= MAX_REPAIR_FUNCTION_LINES {
        return Ok(());
    }
    let end = contiguous_end(
        entries,
        &source.path,
        &source.symbol,
        span.start,
        Some(span),
    );
    if end < span.start + MAX_EXCERPT || end >= span.end || span.end - end > 2 * MAX_EXCERPT {
        return Ok(());
    }
    // Avoid overlapping a disjoint window already fetched near the end.
    if entries.iter().any(|e| {
        e["source"]["path"] == source.path
            && e["source"]["symbol"] == source.symbol
            && e["source"]["definition"] == json!(span)
            && e["source"]["start"]
                .as_u64()
                .is_some_and(|n| n > end as u64)
    }) {
        return Ok(());
    }
    let raw = pinned_source_text(cwd, revision, &source.path, MAX_TARGET_SOURCE_BYTES)?;
    append_windows(
        &raw,
        Source {
            start: end + 1,
            end: span.end,
            ..source.clone()
        },
        entries,
        remaining,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_checkpoint_and_withdrawals_reject_inconsistent_data() {
        let summary = json!({"a":["run"]});
        assert!(restore_pending(Some(&json!([])), Some(&summary)).is_err());
        assert!(
            restore_pending(None, Some(&summary))
                .unwrap()
                .first()
                .unwrap()
                .unqualified()
        );
        assert!(
            serde_json::from_value::<Withdrawal>(json!({
                "article":"a","symbol":"run","reason":"误提","linez":{"start":4,"end":6}
            }))
            .is_err()
        );
    }

    #[test]
    fn coverage_requires_contiguous_windows_of_the_same_definition() {
        let mut request: EvidenceRequest = serde_json::from_value(json!({
            "article":"page","path":"a.c","symbol":"run"
        }))
        .unwrap();
        let mut snippets = json!({"page":[
            {"source":{"path":"a.c","symbol":"run","start":25,"end":35,"definition":{"start":1,"end":35}}},
            {"source":{"path":"a.c","symbol":"run","start":1,"end":24,"definition":{"start":1,"end":35}}}
        ]});
        assert!(covered_request(&request, &snippets));
        snippets["page"][0]["source"]["definition"] = Value::Null;
        assert!(!covered_request(&request, &snippets));
        request.lines = Some(Definition { start: 22, end: 27 });
        assert!(covered_request(&request, &snippets));
        snippets["page"][0]["source"]["start"] = json!(26);
        assert!(!covered_request(&request, &snippets));
        request.lines = None;
        request.anchor = Some("return 3".into());
        assert!(!covered_request(&request, &snippets));
    }

    #[test]
    fn speculative_windows_are_atomic_when_only_the_first_fits() {
        let raw = format!(
            "int run(void) {{\n{}return 1;\n}}\n",
            "  step();\n".repeat(32)
        );
        let source = Source {
            path: "a.c".into(),
            symbol: "run".into(),
            start: 1,
            end: 35,
            definition: Some(Definition { start: 1, end: 35 }),
        };
        let mut entries = vec![];
        let mut budget = MAX_REVIEW_NEIGHBOR_BYTES;
        assert!(append_windows(&raw, source.clone(), &mut entries, &mut budget).unwrap());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1]["kind"], "body_range");
        let cost = MAX_REVIEW_NEIGHBOR_BYTES - budget;
        let mut limited = cost - 1;
        entries.clear();
        assert!(!append_windows(&raw, source, &mut entries, &mut limited).unwrap());
        assert!(entries.is_empty());
        assert_eq!(limited, cost - 1);
    }
}
