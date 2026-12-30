//! Reuse pinned excerpts and prefetch bounded definitions or verified call sites.
use super::*;
pub(super) mod caller_setup;

// Within one draft the normalized request is its own replay-stable key.
type Pending = BTreeSet<EvidenceRequest>;

const REFERENCES_PER_SYMBOL: usize = 4;

// Old checkpoints could append another set of incidental matches for every
// retry. Reapply the current cap only to unresolved symbols. Never discard
// a requested excerpt, a verified definition, or another article's evidence.
pub(super) fn compact_references(
    supplemental: &mut Value,
    pending: &Pending,
    history: &BTreeSet<EvidenceRequest>,
    incoming: &[EvidenceRequest],
) {
    let Some(articles) = supplemental.as_object_mut() else {
        return;
    };
    for (article, items) in articles {
        let Some(items) = items.as_array_mut() else {
            continue;
        };
        let mut counts = BTreeMap::new();
        items.retain(|entry| {
            if entry["kind"] != "reference" {
                return true;
            }
            let Ok(source) = serde_json::from_value::<Source>(entry["source"].clone()) else {
                return true;
            };
            let matches = |r: &EvidenceRequest| r.article == *article && r.symbol == source.symbol;
            if source.definition.is_some() || !pending.iter().any(matches) {
                return true;
            }
            if history
                .iter()
                .chain(pending)
                .chain(incoming)
                .filter(|r| matches(r))
                .any(|r| {
                    r.path.as_ref().is_none_or(|path| path == &source.path)
                        && r.lines
                            .as_ref()
                            .is_none_or(|span| span.start <= source.end && source.start <= span.end)
                })
            {
                return true;
            }
            let count = counts.entry(source.symbol).or_insert(0usize);
            *count += 1;
            *count <= REFERENCES_PER_SYMBOL
        });
    }
}

// A failed locator is not evidence that a symbol is absent. Show bounded
// literal references (including data and macro registrations) after explicit
// requests, without claiming they satisfy the requested range or definition.
pub(super) async fn related_references(
    cwd: &Path,
    revision: &str,
    pending: &Pending,
    evidence: &BTreeMap<String, Value>,
    snippets: &mut serde_json::Map<String, Value>,
    remaining: &mut usize,
    notes: &mut Vec<String>,
) -> Result<(), String> {
    let mut searched = BTreeSet::new();
    for request in pending {
        // An unqualified data member may have no graph definition. Use
        // the pinned article only to rank files and select the language.
        let Some(path) = request
            .path
            .as_deref()
            .or_else(|| evidence.get(&request.article)?["source"]["path"].as_str())
        else {
            continue;
        };
        let name = request.symbol.as_str();
        let prior = snippets
            .get(&request.article)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|item| item["kind"] == "reference" && item["source"]["symbol"] == name)
            .count();
        // Replaying the same unresolved request must not fill the entire
        // draft budget with another batch of incidental matches.
        if prior >= REFERENCES_PER_SYMBOL
            || request.anchor.is_some()
            || !safe_path(path)
            || !identifier(name)
            || name.len() < 3
            || searched.len() >= 4
            || *remaining < 128
            || !searched.insert((&request.article, name))
        {
            continue;
        }
        let Some(ext) = Path::new(path).extension().and_then(|s| s.to_str()) else {
            continue;
        };
        // A wrong line hint must not hide a uniquely located function.
        // Show its complete body only if both windows fit. A declaration,
        // macro or ambiguous name falls through to literal references.
        if let Ok(raw) = pinned_source_text(cwd, revision, path, MAX_TARGET_SOURCE_BYTES) {
            let definition = graph_language(path)
                .ok()
                .and_then(|lang| symbols::index(lang, &raw).ok())
                .and_then(|sites| local_definition(path, &sites, name));
            if let Some(source) = definition {
                let entries = snippets.get(&request.article).and_then(Value::as_array);
                if entries.is_some_and(|list| present(None, list, &source)) {
                    continue;
                }
                let overhead = if entries.is_none() {
                    compact(&request.article)?.len() + 3 + usize::from(!snippets.is_empty())
                } else {
                    0
                };
                let mut available = remaining.saturating_sub(overhead);
                let mut windows = Vec::new();
                if append_windows(&raw, source.clone(), &mut windows, &mut available)
                    .unwrap_or(false)
                {
                    snippets
                        .entry(request.article.clone())
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                        .ok_or("补证行段格式不正确")?
                        .extend(windows);
                    *remaining = available;
                    notes.push(format!(
                        "{} 的 {} 原定位未核实，另附固定版本 {}:{}–{} 的函数体。",
                        request.article, name, path, source.start, source.end
                    ));
                    continue;
                }
            }
        }
        let glob = format!("*.{ext}");
        let scope: &[&str] = match ext {
            "c" | "h" => &["*.c", "*.h"],
            "cc" | "cpp" | "hpp" => &["*.cc", "*.cpp", "*.h", "*.hpp"],
            _ => &[&glob],
        };
        let pattern = format!("(^|[^[:alnum:]_]){name}([^[:alnum:]_]|$)");
        let Ok(mut paths) = pinned_matching_paths(cwd, revision, &pattern, false, scope).await
        else {
            continue;
        };
        paths.sort_by_key(|file| {
            (
                file != path,
                Path::new(file).parent() != Path::new(path).parent(),
            )
        });
        let mut added = 0;
        for file in paths.into_iter().take(MAX_EVIDENCE_CANDIDATES) {
            let Ok(raw) = pinned_source_text(cwd, revision, &file, MAX_TARGET_SOURCE_BYTES) else {
                continue;
            };
            let mut through = 0;
            let mut count = 0;
            for (i, line) in raw.lines().enumerate() {
                if prior + added >= REFERENCES_PER_SYMBOL || count >= 4 {
                    break;
                }
                if i < through || !crate::learn_cite::contains_word(line, name) {
                    continue;
                }
                let span = anchor_lines(&raw, i);
                through = span.end;
                count += 1;
                let source = Source {
                    path: file.clone(),
                    symbol: name.into(),
                    start: span.start,
                    end: span.end,
                    definition: None,
                };
                let Ok(code) = excerpt_from_text(&raw, &source) else {
                    continue;
                };
                let item = json!({"source":source,"code":code,"kind":"reference"});
                let entries = snippets.get(&request.article).and_then(Value::as_array);
                if entries
                    .is_some_and(|list| list.iter().any(|entry| entry["source"] == item["source"]))
                {
                    continue;
                }
                let overhead = match entries {
                    Some(list) => usize::from(!list.is_empty()),
                    None => {
                        compact(&request.article)?.len() + 3 + usize::from(!snippets.is_empty())
                    }
                };
                let cost = compact(&item)?.len() + overhead;
                if cost > *remaining || cost > 2048 {
                    continue;
                }
                snippets
                    .entry(request.article.clone())
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .ok_or("补证行段格式不正确")?
                    .push(item);
                *remaining -= cost;
                added += 1;
            }
        }
        if added > 0 {
            notes.push(format!("{} 的 {} 原定位未核实。另附 {added} 处固定版本原文供核对，匹配本身不能证明定义或执行。",request.article,name));
        }
    }
    Ok(())
}

impl EvidenceRequest {
    pub(super) fn locator_error(&self) -> Option<&'static str> {
        if self.path.as_deref().is_some_and(|p| !safe_path(p)) {
            return Some("path 必须是仓库内相对路径");
        }
        if self.lines.is_some() && self.anchor.is_some() {
            return Some("anchor 与 lines 互斥，只能指定一个");
        }
        if (self.lines.is_some() || self.anchor.is_some()) && self.path.is_none() {
            return Some("path 在指定 lines 或 anchor 时必填");
        }
        if self.lines.as_ref().is_some_and(|l| {
            l.start == 0 || l.end < l.start || l.end - l.start >= MAX_REPAIR_FUNCTION_LINES
        }) {
            return Some("lines 必须从正数开始，结束行不早于起始行，长度不得超过本轮函数取证限制");
        }
        if self
            .anchor
            .as_ref()
            .is_some_and(|a| !(4..=160).contains(&a.trim().len()) || a.contains(['\n', '\r']))
        {
            return Some("anchor 必须是 4 到 160 字节的单行原文");
        }
        None
    }
}

// Model-only wire format. Never weaken stored evidence, withdrawals or citations.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum ModelLines {
    Range(Definition),
    Empty {},
}

fn model_lines<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Definition>, D::Error> {
    Ok(match Option::<ModelLines>::deserialize(d)? {
        Some(ModelLines::Range(span)) => Some(span),
        Some(ModelLines::Empty {}) | None => None,
    })
}

pub(super) fn model_requests<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<EvidenceRequest>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        article: String,
        symbol: String,
        path: Option<String>,
        #[serde(default, deserialize_with = "model_lines")]
        lines: Option<Definition>,
        anchor: Option<String>,
    }
    Ok(Vec::<Request>::deserialize(d)?
        .into_iter()
        .map(|mut r| {
            // An empty file plus the 1..1 placeholder cannot identify a line.
            // Keep real file ranges intact, including a genuine first line.
            if r.path.as_deref() == Some("") && r.anchor.is_none() {
                r.path = None;
                if r.lines == Some(Definition { start: 1, end: 1 }) {
                    r.lines = None;
                }
            }
            EvidenceRequest {
                article: r.article,
                symbol: r.symbol,
                path: r.path,
                lines: r.lines,
                anchor: r.anchor,
            }
        })
        .collect())
}

// Hold the original receipt only for this delegate's single correction.
pub(crate) struct LocatorRepair {
    receipt: Value,
    indices: Vec<usize>,
}

impl LocatorRepair {
    pub(crate) fn new(raw: &str, targets: &[String]) -> Option<Self> {
        let ReviewSubmission::NeedEvidence { requests, .. } = decode(raw).ok()? else {
            return None;
        };
        if raw.len() > 8192
            || requests.len() > MAX_EVIDENCE_REQUESTS
            || requests
                .iter()
                .any(|r| !targets.contains(&r.article) || !identifier(&r.symbol))
        {
            return None;
        }
        let indices: Vec<_> = requests
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.locator_error().map(|_| i))
            .collect();
        if indices.is_empty() {
            return None;
        }
        let mut receipt: Value = decode(raw).ok()?;
        receipt["requests"] = json!(requests);
        Some(Self { receipt, indices })
    }

    pub(crate) fn prompt(&self) -> String {
        format!("\n连续片段最多 {MAX_EXCERPT} 行，完整函数请优先填空对象。仅修复 requests 的下标 {:?}（从 0 开始）。按顺序仅返回 {{\"repairs\":[{{}}]}}，每项只含 path、lines 或 anchor。查唯一定义填空对象 {{}}。引擎保留原文章、符号及其他请求。", self.indices)
    }

    pub(crate) fn apply(self, raw: &str) -> Result<String, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fixes {
            repairs: Vec<Locator>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Locator {
            path: Option<String>,
            #[serde(default, deserialize_with = "model_lines")]
            lines: Option<Definition>,
            anchor: Option<String>,
        }
        let mut receipt = self.receipt;
        let mut requests: Vec<EvidenceRequest> =
            serde_json::from_value(receipt["requests"].take()).map_err(|e| e.to_string())?;
        let fixes = match decode::<Fixes>(raw) {
            Ok(fixes) => fixes.repairs,
            Err(error) => {
                // Older prompts may still return the complete receipt.
                let Ok(ReviewSubmission::NeedEvidence { requests: all, .. }) = decode(raw) else {
                    return Err(error);
                };
                if all.len() != requests.len()
                    || all
                        .iter()
                        .zip(&requests)
                        .any(|(a, b)| a.article != b.article || a.symbol != b.symbol)
                {
                    return Err("修正定位时不能改变请求顺序、文章或符号".into());
                }
                self.indices
                    .iter()
                    .map(|&i| Locator {
                        path: all[i].path.clone(),
                        lines: all[i].lines.clone(),
                        anchor: all[i].anchor.clone(),
                    })
                    .collect()
            }
        };
        // A full positional array can include placeholders or unchanged
        // locator components for valid siblings. Never apply those entries.
        let fixes = if fixes.len() == requests.len() && fixes.len() != self.indices.len() {
            let mut selected = Vec::new();
            for (i, fix) in fixes.into_iter().enumerate() {
                let old = &requests[i];
                if self.indices.contains(&i) {
                    selected.push(fix);
                } else if (fix.path.is_some() && fix.path != old.path)
                    || (fix.lines.is_some() && fix.lines != old.lines)
                    || (fix.anchor.is_some() && fix.anchor != old.anchor)
                {
                    return Err("不能修改已核实的取证定位".into());
                }
            }
            selected
        } else {
            fixes
        };
        if fixes.len() != self.indices.len() {
            return Err("repairs 必须逐项覆盖错误定位".into());
        }
        for (i, fix) in self.indices.into_iter().zip(fixes) {
            // A line-only correction edits the range in the same file. The
            // pinned source reader still checks the requested symbol and span.
            // A new anchor must name its file. {} requests a bare definition.
            let original = &requests[i];
            let keep_path = original.path.as_deref().is_some_and(safe_path)
                && match (&fix.lines, &fix.anchor) {
                    (Some(_), None) => original.lines.is_some(),
                    (None, Some(_)) => original.lines.is_some() && fix.anchor == original.anchor,
                    _ => false,
                };
            if fix.path.is_some() || !keep_path {
                requests[i].path = fix.path;
            }
            requests[i].lines = fix.lines;
            requests[i].anchor = fix.anchor;
        }
        receipt["requests"] = json!(requests);
        compact(&receipt)
    }
}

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
    pub(super) fn withdrawal_id(&self, version: &Value) -> String {
        // Stable across sorting, filtering, retries and checkpoint replay.
        let digest = outline_version(&json!([version, self]).to_string());
        let suffix: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        format!("{}#{suffix}", self.article)
    }

    fn unqualified(&self) -> bool {
        self.path.is_none() && self.lines.is_none() && self.anchor.is_none()
    }
}

impl OutlineReview {
    pub(super) fn apply_withdrawals(&self, pending: &mut Pending) -> Result<(), String> {
        // Resolve against the original set so list order cannot turn an
        // ambiguous withdrawal into a unique match.
        let mut removed = BTreeSet::new();
        let version = json!(self.base);
        for withdrawal in &self.withdraw {
            let (id, item) = match withdrawal {
                Withdrawal::Located(located) => (located.id.as_ref(), Some(located.request())),
                Withdrawal::ById { id, .. } => (Some(id), None),
            };
            let mut candidates = pending.iter().filter(|r| {
                if let Some(id) = id {
                    // An echoed locator may narrow the selection but cannot
                    // override a stale ID or contradict the pinned request.
                    return r.withdrawal_id(&version) == *id && item.as_ref().is_none_or(|echo| {
                        echo.article == r.article && echo.symbol == r.symbol
                            && (echo.path.is_none() || echo.path == r.path)
                            && (echo.lines.is_none() || echo.lines == r.lines)
                            && (echo.anchor.is_none() || echo.anchor == r.anchor)
                    });
                }
                let Some(item) = &item else { return false };
                if pending.contains(item) {
                    return *r == item;
                }
                // Legacy shorthand must resolve uniquely in the original set.
                r.article == item.article && r.symbol == item.symbol
                    && item.lines.is_none() && item.anchor.is_none()
                    && (item.path.is_none() || item.path == r.path)
            });
            let Some(found) = candidates.next() else {
                return Err("withdraw 不在当前草稿待补证清单中，请使用对应的 id".into());
            };
            if candidates.next().is_some()
                || !removed.insert(found.clone())
                || self.requests.contains(found)
                || (id.is_none() && item.as_ref().is_some_and(EvidenceRequest::unqualified)
                    && self.requests.iter().any(|r| r.article == found.article && r.symbol == found.symbol))
            {
                return Err("withdraw 请使用 $supplement_pending 的 id，不能重复、含糊或同时重提同一请求".into());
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

// Join a forward call with a direct caller hint for another reviewed entry.
// Hints nominate candidates only. Recheck both the definition and its outgoing
// call against the pinned tree before spending any of the excerpt budget.
type CallSites<'a> = BTreeSet<(&'a str, usize, &'a str)>;

struct VerifiedLink {
    windows: Vec<Source>,
    raw: String,
}

struct Links<'a> {
    hints: BTreeMap<&'a str, CallSites<'a>>,
    // The pinned revision and hints are fixed for this prefetch. Both hits
    // and misses count once per symbol, even across multiple article roots.
    checked: BTreeMap<String, Option<VerifiedLink>>,
    deadline: tokio::time::Instant,
}

impl<'a> Links<'a> {
    fn new(evidence: &'a BTreeMap<String, Value>) -> Self {
        let mut hints = BTreeMap::<_, CallSites>::new();
        for entry in evidence.values() {
            for hint in entry["caller_hints"].as_array().into_iter().flatten() {
                if hint["depth"] != 1 || hint["callee"] != entry["source"]["symbol"] {
                    continue;
                }
                if let (Some(name), Some(path), Some(line), Some(callee)) = (
                    hint["caller"].as_str(),
                    hint["path"].as_str(),
                    hint["line"].as_u64().and_then(|n| usize::try_from(n).ok()),
                    hint["callee"].as_str(),
                ) {
                    if line > 0 && safe_path(path) && identifier(callee) {
                        hints.entry(name).or_default().insert((path, line, callee));
                    }
                }
            }
        }
        Self {
            hints,
            checked: BTreeMap::new(),
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(2),
        }
    }

    async fn verified(&mut self, cwd: &Path, revision: &str, name: &str) -> Option<&VerifiedLink> {
        let hints = self.hints.get(name)?;
        if !self.checked.contains_key(name) {
            if self.checked.len() >= 2 || tokio::time::Instant::now() >= self.deadline {
                return None;
            }
            let link =
                tokio::time::timeout_at(self.deadline, verify_link(cwd, revision, name, hints))
                    .await
                    .ok()
                    .flatten();
            self.checked.insert(name.into(), link);
        }
        self.checked.get(name)?.as_ref()
    }
}

async fn verify_link(
    cwd: &Path,
    revision: &str,
    name: &str,
    hints: &CallSites<'_>,
) -> Option<VerifiedLink> {
    let request = EvidenceRequest {
        article: String::new(),
        symbol: name.into(),
        path: None,
        lines: None,
        anchor: None,
    };
    // A hinted path must not disambiguate duplicate definitions by itself.
    let source = resolve_definition(cwd, revision, &request, true)
        .await
        .ok()?;
    if !hints.iter().any(|(path, _, _)| *path == source.path) {
        return None;
    }
    let raw = pinned_source_text(cwd, revision, &source.path, MAX_TARGET_SOURCE_BYTES).ok()?;
    let sites = symbols::index("c", &raw).ok()?;
    let def = defining_site(&sites, &source)?;
    let mut windows: Vec<Source> = Vec::new();
    for call in sites.iter().filter(|call| {
        def.contains_call(call)
            && call.start >= source.start
            && call.end <= source.end
            && hints.contains(&(source.path.as_str(), call.start, call.name.as_str()))
    }) {
        if source.end - source.start < 2 * MAX_EXCERPT {
            windows.push(source.clone());
            break;
        }
        // Long dispatchers rarely fit in the neighbor budget. Keep complete
        // calls plus nearby guards, with the original definition span intact.
        if call.end - call.start >= MAX_EXCERPT {
            continue;
        }
        let context = ((MAX_EXCERPT - (call.end - call.start + 1)) / 2).min(4);
        let start = call.start.saturating_sub(context).max(source.start);
        let end = (call.end + context).min(source.end);
        if let Some(last) = windows.last_mut() {
            if start <= last.end + 1 && end.max(last.end) - last.start.min(start) < MAX_EXCERPT {
                last.start = last.start.min(start);
                last.end = last.end.max(end);
                continue;
            }
        }
        windows.push(Source {
            start,
            end,
            ..source.clone()
        });
    }
    (!windows.is_empty()).then_some(VerifiedLink { windows, raw })
}

fn local_definition(path: &str, sites: &[symbols::Site], name: &str) -> Option<Source> {
    let mut defs = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition && s.name == name);
    let def = defs.next()?;
    if defs.next().is_some() || def.end - def.start >= 2 * MAX_EXCERPT {
        return None;
    }
    Some(Source {
        path: path.into(),
        symbol: name.into(),
        start: def.start,
        end: def.end,
        definition: Some(Definition {
            start: def.start,
            end: def.end,
        }),
    })
}

fn present(entry: Option<&Value>, entries: &[Value], source: &Source) -> bool {
    entry.is_some_and(|e| already_shown(e, source))
        || entries.iter().any(|e| {
            e["source"]["path"] == source.path
                && e["source"]["symbol"] == source.symbol
                && e["source"]["definition"] == json!(source.definition)
        })
}

fn calls<'a>(sites: &'a [symbols::Site], root: &Source) -> Vec<&'a str> {
    let Some(def) = defining_site(sites, root) else { return Vec::new() };
    let mut names = HashSet::new();
    sites
        .iter()
        .filter(move |s| {
            def.contains_call(s)
                && root.start <= s.start
                && s.end <= root.end
                && s.name != root.symbol
                && identifier(&s.name)
                && names.insert(s.name.as_str())
        })
        .map(|s| s.name.as_str())
        .take(23)
        .collect()
}

// Some short helpers delegate their return condition to a second predicate
// missing from the survey. Only follow one local edge, never a name search.
pub(super) fn condition_bodies(raw: &str, source: &Source) -> Vec<Value> {
    let Ok(language) = graph_language(&source.path) else { return Vec::new() };
    let Ok(sites) = symbols::index(language, raw) else { return Vec::new() };
    let Some(root) = local_definition(&source.path, &sites, &source.symbol) else {
        return Vec::new();
    };
    if root.start != source.start || root.end != source.end {
        return Vec::new();
    }
    let nested = calls(&sites, &root).into_iter()
        .filter_map(|name| local_definition(&source.path, &sites, name))
        .filter(|s| s.end < root.start || s.start > root.end)
        .find(|s| validate_citation_range(s).is_ok());
    std::iter::once(root).chain(nested)
        .filter(|s| validate_citation_range(s).is_ok())
        .map(|s| {
            let code: Vec<_> = raw.lines().skip(s.start - 1).take(s.end - s.start + 1).collect();
            json!({"source":s, "code":code})
        }).collect()
}

#[test]
fn condition_bodies_stop_after_one_local_edge_and_skip_ambiguous_names() {
    let raw = "int deep(void){return 1;}\nint skip(void){return deep();}\nint prep(void){return skip();}";
    let source = Source {
        path: "test.c".into(), symbol: "prep".into(), start: 3, end: 3, definition: None,
    };
    let bodies = condition_bodies(raw, &source);
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[1]["source"]["symbol"], "skip");
    assert_eq!(condition_bodies(&format!("{raw}\nint skip(void){{return 0;}}"), &source).len(), 1);
}

// Prefer a verified path back to a cited function. Otherwise keep local
// breadth-first expansion, even when graph hints are missing or stale.
pub(super) async fn prefetch_neighbors(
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
    enum Pass {
        Link,
        Direct,
        Second,
    }
    let mut links = Links::new(evidence);
    let mut cached = None;
    let mut reserve = 0;
    for pass in [Pass::Link, Pass::Direct, Pass::Second] {
        if matches!(pass, Pass::Link) && links.hints.is_empty() {
            continue;
        }
        'root: for (article, root) in std::mem::take(&mut level) {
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
            let entry = evidence.get(&article);
            let direct = calls(sites, &root);
            if matches!(pass, Pass::Link) {
                let mut paths: Vec<_> = direct.iter().map(|name| (*name, None)).collect();
                for name in &direct {
                    if let Some(local) = local_definition(&root.path, sites, name) {
                        for next in calls(sites, &local) {
                            if links.hints.contains_key(next) {
                                paths.push((next, Some(local.clone())));
                            }
                        }
                    }
                }
                for (name, via) in paths {
                    // Short local functions already participate in the ordinary
                    // breadth-first pass. Reserve lookups for missing evidence.
                    if !links.hints.contains_key(name)
                        || local_definition(&root.path, sites, name).is_some()
                    {
                        continue;
                    }
                    let Some(link) = links.verified(cwd, revision, name).await else {
                        continue;
                    };
                    // Never leave half of a speculative chain in the checkpoint.
                    let mut batch = Vec::new();
                    let mut left = *remaining;
                    if let Some(local) = via {
                        if present(entry, entries, &local) {
                            if !entry.is_some_and(|e| already_shown(e, &local))
                                && contiguous_end(
                                    entries,
                                    &local.path,
                                    &local.symbol,
                                    local.start,
                                    local.definition.as_ref(),
                                ) < local.end
                            {
                                continue;
                            }
                        } else if !append_windows(raw, local, &mut batch, &mut left)
                            .unwrap_or(false)
                        {
                            continue;
                        }
                    }
                    let via_len = batch.len();
                    for target in &link.windows {
                        let whole = target.definition.as_ref().is_some_and(|span| {
                            span.start == target.start && span.end == target.end
                        });
                        if (whole && present(entry, entries, target))
                            || entry.is_some_and(|e| already_shown(e, target))
                            || contiguous_end(
                                entries,
                                &target.path,
                                &target.symbol,
                                target.start,
                                target.definition.as_ref(),
                            ) >= target.end
                        {
                            continue;
                        }
                        let _ = append_windows(&link.raw, target.clone(), &mut batch, &mut left);
                    }
                    if batch.len() > via_len {
                        entries.extend(batch);
                        *remaining = left;
                        // After a verified link, leave a quarter of the draft
                        // budget for later review rounds. Other links may use it.
                        reserve = MAX_REVIEW_NEIGHBOR_BYTES / 4;
                        continue 'root;
                    }
                }
                level.push((article, root));
                continue;
            }
            if *remaining <= reserve {
                return;
            }
            for name in direct {
                let Some(source) = local_definition(&root.path, sites, name) else {
                    continue;
                };
                if present(entry, entries, &source) {
                    continue;
                }
                let mut left = *remaining - reserve;
                if append_windows(raw, source.clone(), entries, &mut left).unwrap_or(false) {
                    *remaining = left + reserve;
                    if matches!(pass, Pass::Direct) {
                        level.push((article.clone(), source));
                    }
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

// The reviewer sees primary, supporting and supplemental excerpts together.
// Only count actual code windows. Metadata about an omitted definition or a
// similarly named symbol in another article cannot satisfy a line request.
pub(super) fn visible_lines(request: &EvidenceRequest, article: &Value, extra: &Value) -> bool {
    let (Some(path), Some(lines), None) = (&request.path, &request.lines, &request.anchor) else {
        return false;
    };
    visible_ranges(article, &extra[&request.article], path, &request.symbol)
        .iter().any(|&(start, end)| start <= lines.start && end >= lines.end)
}

fn visible_ranges(article: &Value, extra: &Value, path: &str, symbol: &str) -> Vec<(usize, usize)> {
    let mut ranges: Vec<_> = std::iter::once(article)
        .chain(article["supporting_evidence"].as_array().into_iter().flatten())
        .chain(extra.as_array().into_iter().flatten())
        .filter_map(|entry| {
            let source = &entry["source"];
            if source["path"] != path || source["symbol"] != symbol {
                return None;
            }
            let start = usize::try_from(source["start"].as_u64()?).ok()?;
            let end = usize::try_from(source["end"].as_u64()?).ok()?;
            let code = entry["code"].as_array()?;
            (start > 0 && end.checked_sub(start)? + 1 == code.len() && code.iter().all(Value::is_string))
                .then_some((start, end))
        })
        .collect();
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        match merged.last_mut() {
            Some((_, hi)) if start <= hi.saturating_add(1) => *hi = (*hi).max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

// Project the union for the primary symbol, excluding temporary review
// supplements. A reviewer can distinguish a window boundary from a gap.
pub(super) fn show_cited_ranges(article: &mut Value) {
    let source = &article["source"];
    let (Some(path), Some(symbol)) = (source["path"].as_str(), source["symbol"].as_str()) else {
        return;
    };
    if article["supporting_evidence"].as_array().is_none_or(Vec::is_empty) {
        return;
    }
    let ranges = visible_ranges(article, &Value::Null, path, symbol);
    if !ranges.is_empty() {
        article["primary_symbol_cited_ranges"] = json!(ranges);
    }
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
    if *remaining == 0 || span.start == 0 || span.end < span.start {
        return Ok(());
    }
    let end = contiguous_end(
        entries,
        &source.path,
        &source.symbol,
        span.start,
        Some(span),
    );
    if end.saturating_sub(span.start) < MAX_EXCERPT || end >= span.end {
        return Ok(());
    }
    // A long function can still have a short gap between a verified prefix
    // and a later window. Stop before the first disjoint window, even if
    // another excerpt follows it. Never widen beyond the pinned definition.
    let next = matching_ranges(entries, &source.path, &source.symbol, Some(span))
        .into_iter()
        .map(|(start, _)| start)
        .find(|&start| start > end && start <= span.end);
    let through = match next {
        Some(start) if start - end - 1 <= MAX_REPAIR_FUNCTION_LINES => start - 1,
        None if span.end - span.start < MAX_REPAIR_FUNCTION_LINES
            && span.end - end <= 2 * MAX_EXCERPT =>
        {
            span.end
        }
        _ => return Ok(()),
    };
    let raw = pinned_source_text(cwd, revision, &source.path, MAX_TARGET_SOURCE_BYTES)?;
    append_windows(
        &raw,
        Source {
            start: end + 1,
            end: through,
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
    fn compact_only_excess_incidental_references_for_unresolved_symbols() {
        let request = |line| EvidenceRequest {
            article: "page".into(),
            symbol: "member".into(),
            path: Some("x.c".into()),
            lines: Some(Definition {
                start: line,
                end: line,
            }),
            anchor: None,
        };
        let pending = Pending::from([request(7)]);
        let history = Pending::from([request(8)]);
        let mut refs: Vec<_> = (1..=9)
            .map(|line| {
                json!({"kind":"reference",
            "source":{"path":"x.c","symbol":"member","start":line,"end":line},"code":["member"]})
            })
            .collect();
        refs.push(json!({"kind":"definition","source":{"path":"x.c","symbol":"member","start":10,"end":10}}));
        let mut items = json!({"page":refs,"other":refs});
        for _ in 0..2 {
            compact_references(&mut items, &pending, &history, &[request(9)]);
            assert_eq!(items["other"], json!(refs));
            let lines: Vec<_> = items["page"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["source"]["start"].as_u64().unwrap())
                .collect();
            assert_eq!(lines, [1, 2, 3, 4, 7, 8, 9, 10]);
        }
    }

    #[test]
    fn bridge_long_pinned_function_only_when_the_whole_gap_fits() {
        let repo = tempfile::tempdir().unwrap();
        let cwd = repo.path();
        git(cwd, &["init", "-q"]).unwrap();
        let mut lines = vec!["    ;"; MAX_REPAIR_FUNCTION_LINES + 50];
        lines[0] = "void run(void) {";
        lines[73] = "    check();";
        *lines.last_mut().unwrap() = "}";
        std::fs::write(cwd.join("run.c"), lines.join("\n")).unwrap();
        git(cwd, &["add", "."]).unwrap();
        git(
            cwd,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "snapshot",
            ],
        )
        .unwrap();
        let revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        std::fs::write(cwd.join("run.c"), "dirty").unwrap();
        let window = |start, end| Source {
            path: "run.c".into(),
            symbol: "run".into(),
            start,
            end,
            definition: Some(Definition {
                start: 1,
                end: lines.len(),
            }),
        };
        let head = window(25, 48);
        let mut parts = vec![
            json!({"source":window(1,24)}),
            json!({"source":head}),
            json!({"source":window(105,115)}),
        ];
        let mut bytes = 1;
        complete_prefix(cwd, revision.trim(), &head, &mut parts, &mut bytes).unwrap();
        assert_eq!((parts.len(), bytes), (3, 1));
        bytes = MAX_REVIEW_TAIL_BYTES;
        for _ in 0..2 {
            complete_prefix(cwd, revision.trim(), &head, &mut parts, &mut bytes).unwrap();
            assert_eq!(parts.len(), 6);
            assert_eq!(parts[3]["source"]["start"], 49);
            assert_eq!(parts[4]["code"][1], "    check();");
            assert_eq!(parts[5]["source"]["end"], 104);
        }
    }

    fn edge(path: &str, callee: &str, line: usize) -> Value {
        json!({"source":{"symbol":callee},"caller_hints":[
            {"depth":1,"path":path,"caller":"bridge","callee":callee,"line":line}
        ]})
    }

    #[tokio::test]
    async fn long_bridge_keeps_distinct_verified_calls_and_ignores_stale_hints() {
        let repo = tempfile::tempdir().unwrap();
        let cwd = repo.path();
        git(cwd, &["init", "-q"]).unwrap();
        let mut lines = vec!["    ;"; 80];
        lines[0] = "static inline void bridge(void) {";
        lines[10] = "    first(";
        lines[11] = "        42);";
        lines[34] = "    /* fake(); */";
        lines[65] = "    second();";
        lines[79] = "}";
        let branch = lines.join("\n") + "\nvoid local_entry(void) { bridge(); }";
        std::fs::write(cwd.join("branch.h"), branch).unwrap();
        std::fs::write(cwd.join("root.c"), "void entry(void) { bridge(); }").unwrap();
        git(cwd, &["add", "."]).unwrap();
        git(
            cwd,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "snapshot",
            ],
        )
        .unwrap();
        let revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        std::fs::write(cwd.join("branch.h"), "void bridge(void) { changed(); }").unwrap();
        let root = Source {
            path: "root.c".into(),
            symbol: "entry".into(),
            start: 1,
            end: 1,
            definition: Some(Definition { start: 1, end: 1 }),
        };
        let evidence = BTreeMap::from([
            ("a".into(), edge("branch.h", "first", 11)),
            ("b".into(), edge("branch.h", "second", 66)),
            ("c".into(), edge("branch.h", "first", 11)),
            ("d".into(), edge("branch.h", "fake", 35)),
            ("e".into(), edge("wrong.h", "second", 66)),
        ]);
        let local = Source {
            path: "branch.h".into(),
            symbol: "local_entry".into(),
            start: 81,
            end: 81,
            definition: Some(Definition { start: 81, end: 81 }),
        };
        // A stale candidate cannot exhaust the two-symbol lookup budget
        // just because several articles reference the same name.
        let mut probes = evidence.clone();
        let mut stale = edge("missing.h", "first", 11);
        stale["caller_hints"][0]["caller"] = json!("absent");
        probes.insert("missing".into(), stale);
        let mut links = Links::new(&probes);
        for _ in 0..2 {
            assert!(links
                .verified(cwd, revision.trim(), "absent")
                .await
                .is_none());
        }
        assert!(links
            .verified(cwd, revision.trim(), "bridge")
            .await
            .is_some());
        assert_eq!(links.checked.len(), 2);

        for origin in [root, local] {
            let mut snippets = json!({"page":[]});
            let mut remaining = MAX_REVIEW_NEIGHBOR_BYTES;
            for _ in 0..2 {
                prefetch_neighbors(
                    cwd,
                    revision.trim(),
                    vec![("page".into(), origin.clone())],
                    &evidence,
                    snippets.as_object_mut().unwrap(),
                    &mut remaining,
                )
                .await;
                let entries = snippets["page"].as_array().unwrap();
                assert_eq!(entries.len(), 2, "{entries:?}");
                for (item, line) in entries.iter().zip([11, 66]) {
                    let source: Source = serde_json::from_value(item["source"].clone()).unwrap();
                    assert!(source.start <= line && source.end >= line);
                    assert!(source.end - source.start < MAX_EXCERPT);
                    assert_eq!(item["kind"], "body_range");
                    assert_eq!(
                        item["code"],
                        json!(excerpt(cwd, revision.trim(), &source).unwrap())
                    );
                }
                assert!(entries[0]["code"].to_string().contains("42);"));
                assert!(!covered_request(
                    &EvidenceRequest {
                        article: "page".into(),
                        path: Some("branch.h".into()),
                        symbol: "bridge".into(),
                        lines: None,
                        anchor: None,
                    },
                    &snippets
                ));
                assert_eq!(
                    MAX_REVIEW_NEIGHBOR_BYTES - remaining,
                    compact(&snippets["page"]).unwrap().len() - 1
                );
            }
        }
    }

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
    fn visible_lines_require_real_contiguous_code_for_the_same_owner() {
        let request: EvidenceRequest = serde_json::from_value(json!({
            "article":"page","path":"a.c","symbol":"run","lines":{"start":2,"end":5}
        })).unwrap();
        let mut article = json!({"source":{"path":"a.c","symbol":"run","start":1,"end":2},
            "code":["a","b"],"supporting_evidence":[
                {"source":{"path":"a.c","symbol":"run","start":3,"end":4},"code":["c","d"]}]});
        let last = json!({"source":{"path":"a.c","symbol":"run","start":5,"end":5},"code":["e"]});
        let extra = json!({"page":[last]});
        assert!(visible_lines(&request, &article, &extra));
        show_cited_ranges(&mut article);
        assert_eq!(article["primary_symbol_cited_ranges"], json!([[1,4]]));
        assert!(!visible_lines(&request, &article, &json!({"other":[last]})));
        article["supporting_evidence"][0]["code"] = json!(["c"]);
        assert!(!visible_lines(&request, &article, &extra));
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

// A reviewer cannot edit comments in the pinned repository. Project the
// executable lines only in the review copy. Parse the entire file so that
// comments spanning the excerpt boundary and string literals remain distinct.
pub(super) fn executable_lines(path: &str, raw: &str) -> Option<String> {
    let mut parser = symbols::parser_for(graph_language(path).ok()?).ok()?;
    let tree = parser.parse(raw, None)?;
    let mut bytes = raw.as_bytes().to_vec();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if matches!(node.kind(), "comment" | "line_comment" | "block_comment") {
            for b in &mut bytes[node.byte_range()] {
                if !matches!(*b, b'\n' | b'\r') {
                    *b = b' ';
                }
            }
        } else if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return String::from_utf8(bytes).ok();
            }
        }
    }
}

// A bare C macro statement has no call edge. Show its pinned definition
// as read-only context, without claiming which build configuration is active.
fn macro_context(cwd: &Path, revision: &str, name: &str) -> Option<Value> {
    if !identifier(name) || name.bytes().any(|b| b.is_ascii_lowercase())
        || revision.len() < 40 || !revision.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let pattern = format!(r"^[[:blank:]]*#[[:blank:]]*(define|undef)[[:blank:]]+{name}([^a-zA-Z0-9_]|$)");
    let hits = git(cwd, &["grep", "-l", "-z", "-E", "-e", &pattern, revision, "--", "*.h", "*.c"]).ok()?;
    let hit = std::str::from_utf8(&hits).ok()?.strip_suffix('\0')?;
    if hit.contains('\0') { return None; }
    let path = hit.strip_prefix(revision)?.strip_prefix(':')?;
    let raw = source_text(cwd, revision, path).ok()?;
    let re = regex::Regex::new(&format!("(?m){pattern}")).ok()?;
    let mut directives = re.find_iter(&raw);
    let at = directives.next()?.start();
    if directives.next().is_some() { return None; }
    let offset = at + raw[at..].find('#')?;
    let tree = symbols::parser_for("c").ok()?.parse(&raw, None)?;
    let mut node = tree.root_node().descendant_for_byte_range(offset, offset + 1)?;
    while node.kind() != "preproc_def" { node = node.parent()?; }
    if node.has_error() || node.start_byte() != offset
        || node.child_by_field_name("name")?.utf8_text(raw.as_bytes()).ok()? != name
    {
        return None;
    }
    let text = node.utf8_text(raw.as_bytes()).ok()?.trim_end();
    if text.len() > 1024 || text.lines().count() > 12 || text.ends_with('\\') {
        return None;
    }
    let start = node.start_position().row + 1;
    let code: Vec<_> = text.lines().collect();
    Some(json!({"source":{"symbol":name,"path":path,"start":start,"end":start+code.len()-1},
        "code":code,"kind":"macro_definition"}))
}

// Rebuild the gap from the pinned file, including for old checkpoints.
// Keep the nearest whole lines and report any omitted range explicitly.
fn preceding_context(
    fields: &serde_json::Map<String, Value>,
    files: &BTreeMap<String, Option<(String, String)>>,
    budget: usize,
) -> Option<Value> {
    let source: Source = serde_json::from_value(fields.get("source")?.clone()).ok()?;
    let span = source.definition.as_ref()?;
    let (raw, code) = files.get(&source.path)?.as_ref()?;
    let mut start = span.start;
    if let Some(header) = fields.get("definition_context") {
        let loc = &header["source"];
        if loc["path"] == source.path && loc["symbol"] == source.symbol && loc["start"] == start {
            start = usize::try_from(loc["end"].as_u64()?).ok()?.checked_add(1)?;
        }
    }
    if start == 0 || start >= source.start || covering_definition(raw, &source).ok()? != source.definition {
        return None;
    }
    let first = start.max(source.start.saturating_sub(MAX_REPAIR_FUNCTION_LINES));
    let mut lines: Vec<_> = code.lines().enumerate().take(source.start - 1).skip(first - 1)
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(i, line)| (i + 1, format!("{} {}", i + 1, line.trim_end())))
        .collect();
    if lines.is_empty() && first == start {
        return None;
    }
    let mut context = json!({"path":source.path, "lines":[]});
    let mut available = budget.checked_sub(context.to_string().len())?;
    let mut omitted_end = first - 1;
    let mut keep = lines.len();
    for (number, line) in lines.iter().rev() {
        let cost = json!(line).to_string().len() + usize::from(keep < lines.len());
        let Some(left) = available.checked_sub(cost) else {
            omitted_end = *number;
            break;
        };
        available = left;
        keep -= 1;
    }
    if omitted_end >= start {
        // Reserve space for the marker by dropping more lines from the front.
        loop {
            let marker = json!({"start":start,"end":omitted_end});
            let cost = r#","omitted_lines":"#.len() + marker.to_string().len();
            if cost <= available {
                context["omitted_lines"] = marker;
                break;
            }
            let (number, line) = lines.get(keep)?;
            omitted_end = *number;
            keep += 1;
            available += json!(line).to_string().len() + usize::from(keep < lines.len());
        }
    }
    context["lines"] = Value::Array(lines.drain(keep..).map(|(_, line)| Value::String(line)).collect());
    Some(context)
}

pub(super) fn project_code(
    cwd: &Path, revision: &str, evidence: &mut BTreeMap<String, Value>,
    scope: Option<&review::ReviewScope>,
) {
    let mut files = BTreeMap::new();
    let mut lookups = 2;
    let mut project = |source: &Source, lines: &mut Vec<Value>| {
        if validate_citation_range(source).is_err() || lines.len() != source.end - source.start + 1 {
            return None;
        }
        let file = files.entry(source.path.clone()).or_insert_with(|| {
            let raw = source_text(cwd, revision, &source.path).ok()?;
            let code = executable_lines(&source.path, &raw)?;
            Some((raw, code))
        });
        let Some((raw, code)) = file else { return None };
        let start = source.start - 1;
        if !raw.lines().skip(start).take(lines.len()).map(Some).eq(lines.iter().map(Value::as_str)) {
            return None;
        }
        let excerpt: Vec<_> = code.lines().skip(start).take(lines.len()).collect();
        if excerpt.iter().any(|s| !s.trim().is_empty()) {
            for (line, text) in lines.iter_mut().zip(excerpt) {
                if line.as_str() != Some(text) {
                    *line = Value::String(text.trim_end().to_owned());
                }
            }
        }
        if lookups == 0 || graph_language(&source.path).ok()? != "c" { return None; }
        let name = lines.iter().filter_map(Value::as_str)
            .filter_map(|line| line.trim().strip_suffix(';').map(str::trim))
            .find(|name| identifier(name) && name.bytes().any(|b| b.is_ascii_uppercase())
                && !name.bytes().any(|b| b.is_ascii_lowercase()))?;
        lookups -= 1;
        let mut hint = macro_context(cwd, revision, name)?;
        if let Ok(Some(bounds)) = covering_definition(raw, source) {
            hint["enclosing_function"] = json!({
                "path":source.path, "symbol":source.symbol, "start":bounds.start, "end":bounds.end
            });
        }
        Some(hint)
    };
    fn visit(value: &mut Value, project: &mut impl FnMut(&Source, &mut Vec<Value>) -> Option<Value>) {
        match value {
            Value::Array(values) => values.iter_mut().for_each(|v| visit(v, project)),
            Value::Object(fields) => {
                fields.remove("macro_context");
                let mut hint = None;
                if let Some(source) = fields.get("source").and_then(|s| serde_json::from_value(s.clone()).ok()) {
                    if let Some(Value::Array(lines)) = fields.get_mut("code") {
                        hint = project(&source, lines);
                    }
                }
                fields.values_mut().for_each(|v| visit(v, project));
                if let Some(context) = hint { fields.insert("macro_context".into(), context); }
            }
            _ => {}
        }
    }
    for (key, value) in evidence.iter_mut() {
        if !key.starts_with('$') || matches!(key.as_str(), "$shared_setup_evidence" | "$prerequisite_evidence") {
            visit(value, &mut project);
        }
    }
    // Reuse only already verified Git blobs. Rebuild on every projection;
    // a persisted suggestion cannot supply executable lines or grant edits.
    let mut remaining = MAX_REVIEW_TAIL_BYTES;
    let mut preceding_bytes = MAX_REVIEW_TAIL_BYTES;
    let mut guard_bytes = MAX_REVIEW_TAIL_BYTES;
    for (key, value) in evidence {
        let Some(fields) = value.as_object_mut() else { continue };
        fields.remove("preceding_context");
        fields.remove("prior_returns");
        if !key.starts_with('$') && guard_bytes > 0 {
            let facts = fields.get("source").and_then(|v| serde_json::from_value::<Source>(v.clone()).ok())
                .and_then(|source| {
                    let (raw, _) = files.get(&source.path)?.as_ref()?;
                    return_facts::branches::prior_returns(raw, &source, source.definition.as_ref()?)
                });
            if let Some(value) = facts {
                if let Some(left) = guard_bytes.checked_sub(value.to_string().len()) {
                    fields.insert("prior_returns".into(), value);
                    guard_bytes = left;
                }
            }
        }
        if !key.starts_with('$') && preceding_bytes > 0 {
            if let Some(context) = preceding_context(fields, &files, preceding_bytes) {
                if let Some(left) = preceding_bytes.checked_sub(context.to_string().len()) {
                    fields.insert("preceding_context".into(), context);
                    preceding_bytes = left;
                }
            }
        }
        fields.remove("experiment_line_context");
        let Some((path, requested)) = scope.and_then(|s| s.experiment_context(key, revision)) else { continue };
        let Some(Some((_, code))) = files.get(path) else { continue };
        let lines: Vec<_> = code.lines().enumerate()
            .filter(|(i, line)| requested.contains(&(i + 1)) && !line.trim().is_empty())
            .map(|(i, line)| format!("{} {}", i + 1, line.trim_end()))
            .collect();
        if lines.is_empty() { continue; }
        let context = json!({"path":path, "lines":lines});
        let bytes = context.to_string().len();
        if bytes <= remaining {
            fields.insert("experiment_line_context".into(), context);
            remaining -= bytes;
        }
    }
}

#[test]
fn macro_context_uses_only_unique_pinned_object_definitions() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    git(cwd, &["init", "-q"]).unwrap();
    let header = "#define SETUP \\\n  int x = init()\n#define DUP 1\n#define DUP 2\n#define CALL(x) (x)\n#define OTHER 1\n";
    std::fs::write(cwd.join("a.h"), header).unwrap();
    std::fs::write(cwd.join("b.h"), "#define OTHER 2\n").unwrap();
    std::fs::write(cwd.join("a.c"), "void f() {\n SETUP;\n}\n").unwrap();
    git(cwd, &["add", "."]).unwrap();
    git(cwd, &["-c", "user.name=Book", "-c", "user.email=book@example.invalid",
        "-c", "core.hooksPath=/dev/null", "commit", "-qm", "pin"]).unwrap();
    let rev = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
    let rev = rev.trim();
    std::fs::write(cwd.join("a.h"), "#define SETUP dirty\n").unwrap();
    let mut view = BTreeMap::from([("lesson".into(), json!({
        "source":{"path":"a.c","symbol":"f","start":2,"end":2},"code":[" SETUP;"]
    }))]);
    project_code(cwd, rev, &mut view, None);
    let hint = &view["lesson"]["macro_context"];
    assert_eq!(hint["source"]["path"], "a.h");
    assert_eq!(hint["code"][1], "  int x = init()");
    assert_eq!(hint["enclosing_function"]["end"], 3);
    let source: Source = serde_json::from_value(view["lesson"]["source"].clone()).unwrap();
    let check = |text| definition_claim_error(cwd, rev, &source, text);
    assert!(check("从 f 函数定义（a.c:1-2）看").unwrap().contains("a.c:1-3"));
    for valid in ["f 的完整定义（a.c:1-3）", "f 片段（a.c:1-2）",
        "g 函数定义（a.c:1-2）", "f 函数定义（b.c:1-2）"] {
        assert!(check(valid).is_none());
    }
    assert_eq!(view["lesson"]["source"]["end"], 2);
    for bad in ["DUP", "OTHER", "CALL", "setup", "SETUP|OTHER"] {
        assert!(macro_context(cwd, rev, bad).is_none());
    }
}

#[test]
fn review_projects_only_matching_pinned_code_and_keeps_absolute_lines() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    git(cwd, &["init", "-q"]).unwrap();
    let raw = "void f() { /* 开始\n * example 20 */\n puts(\"/* literal */\"); // 无关\n}\n";
    std::fs::write(cwd.join("a.c"), raw).unwrap();
    git(cwd, &["add", "a.c"]).unwrap();
    git(cwd, &["-c", "user.name=Book", "-c", "user.email=book@example.invalid",
        "-c", "core.hooksPath=/dev/null", "commit", "-qm", "pin"]).unwrap();
    let revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
    std::fs::write(cwd.join("a.c"), "dirty").unwrap();
    let source = json!({"path":"a.c","symbol":"f","start":2,"end":3});
    let code = raw.lines().skip(1).take(2).collect::<Vec<_>>();
    let evidence = json!({
        "$graph":{"key":{"revision":revision.trim()}},
        "a":{"source":source,"code":code},
        "b":{"source":source,"code":["stale",code[1]]},
        "$supplemental":{"a":[{"source":source,"code":code}]}
    });
    let mut review: OutlineReview = serde_json::from_value(json!({
        "base":[], "approved":false, "reason":"legacy",
        "issues":[{"target":"articles.a.supporting_sources","requirement":"remove example"}]
    })).unwrap();
    assert!(review.stale_citation_view(cwd, &evidence.to_string()));
    let mut current = evidence.clone();
    current["$review_projection"] = json!({"revision":revision.trim(),"version":1});
    assert!(!review.stale_citation_view(cwd, &current.to_string()));
    review.issues[0].target = "articles.a.question".into();
    assert!(!review.stale_citation_view(cwd, &evidence.to_string()));
    let view: Value = decode(&review_view(&evidence.to_string(), None, Some(cwd), None)).unwrap();
    assert_eq!(view["a"]["code"], json!(["2 ", "3  puts(\"/* literal */\");"]));
    assert_eq!(view["b"]["code"][1], format!("3 {}", code[1]));
    assert_eq!(view["$supplemental"]["a"][0]["code"][0], format!("2 {}", code[0]));
}

#[test]
fn tail_review_keeps_early_returns_between_header_and_citation() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    git(cwd, &["init", "-q"]).unwrap();
    let raw = format!("int f(int x) {{\n{} if (x != 0) {{\n  return 1;\n }}\n if (!x) return 2;\n return 0;\n}}\n",
        "\n".repeat(MAX_EXCERPT - 2));
    std::fs::write(cwd.join("a.c"), &raw).unwrap();
    git(cwd, &["add", "a.c"]).unwrap();
    git(cwd, &["-c", "user.name=Book", "-c", "user.email=book@example.invalid",
        "-c", "core.hooksPath=/dev/null", "commit", "-qm", "pin"]).unwrap();
    let revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
    std::fs::write(cwd.join("a.c"), "dirty").unwrap();
    let source = Source {
        path: "a.c".into(), symbol: "f".into(), start: MAX_EXCERPT + 4, end: MAX_EXCERPT + 5,
        definition: Some(Definition { start: 1, end: MAX_EXCERPT + 5 }),
    };
    let mut budget = MAX_REPAIR_SOURCE_BYTES;
    let header = experiment_header(cwd, revision.trim(), &source, &mut budget).unwrap();
    let evidence = json!({
        "$graph":{"key":{"revision":revision.trim()}},
        "a":{"source":source, "code":excerpt_from_text(&raw, &source).unwrap(),
            "definition_context":header, "preceding_context":{"lines":["stale"]}}
    });
    let view: Value = decode(&review_view(&evidence.to_string(), None, Some(cwd), None)).unwrap();
    assert_eq!(view["a"]["preceding_context"]["lines"], json!([
        format!("{}   return 1;", MAX_EXCERPT + 1), format!("{}  }}", MAX_EXCERPT + 2),
        format!("{}  if (!x) return 2;", MAX_EXCERPT + 3)
    ]));
    assert_eq!(view["a"]["source"], json!(source));
}

#[test]
fn preceding_gap_shows_more_than_one_window_and_marks_budget_cuts() {
    let raw = format!("int f(int x) {{\n{} return x;\n}}\n", " if (x) return 1;\n".repeat(60));
    let files = BTreeMap::from([("a.c".into(), Some((raw.clone(), raw)))]);
    let item = json!({
        "source":{"path":"a.c","symbol":"f","start":62,"end":63,"definition":{"start":1,"end":63}},
        "definition_context":{"source":{"path":"a.c","symbol":"f","start":1,"end":24}}
    });
    let fields = item.as_object().unwrap();
    let full = preceding_context(fields, &files, MAX_REVIEW_TAIL_BYTES).unwrap();
    assert_eq!(full["lines"].as_array().unwrap().len(), 37);
    assert!(full.get("omitted_lines").is_none());
    for budget in [1, 80, 120, 256, 512] {
        let Some(view) = preceding_context(fields, &files, budget) else {
            assert_eq!(budget, 1);
            continue;
        };
        assert!(view.to_string().len() <= budget);
        assert_eq!(view["omitted_lines"]["start"], 25);
        let last = view["omitted_lines"]["end"].as_u64().unwrap();
        let lines = view["lines"].as_array().unwrap();
        assert_eq!(lines.len() as u64 + last, 61);
        if let Some(first) = lines.first() {
            assert_eq!(first, &format!("{}  if (x) return 1;", last + 1));
        }
    }
}
