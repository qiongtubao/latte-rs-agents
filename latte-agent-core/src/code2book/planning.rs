//! Bounded navigation of the pinned tree. A name match is not proof of dispatch.
use super::*;

pub(super) mod blueprint;
pub(super) mod checkpoints;
pub(super) mod entry;
mod inference;
mod experiment_facts;
pub(super) use experiment_facts::{Prediction, MAX_FORWARDERS, forwards_at};
pub(super) mod return_variants;
mod index;
pub(super) mod operation;
pub(super) mod placement;
pub(super) mod requested_examples;

const MAX_ROUTE_FILES: usize = 24;
pub(super) const MAX_ROUTE_DEFINITIONS: usize = 80;
pub(super) const MAX_CALLS_PER_DEFINITION: usize = 8;
const MAX_CALL_CONTEXT_BYTES: usize = 8 * 1024;

#[derive(Deserialize, Serialize, Debug)]
#[serde(untagged)]
enum Cases {
    Structured([ExperimentCase; 2]),
    // Checkpoints carry their original survey and must stay reproducible.
    Legacy([LegacyCase; 2]),
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct ExperimentCase {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixed: Option<FixedExperiment>,
    case_id: String,
    action: String,
    expected: Expected,
}

#[derive(Clone, Deserialize, Serialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct FixedExperiment {
    startup: String,
    observe: String,
}

impl ExperimentCase {
    fn fixed_text(&self) -> Option<(String, &str)> {
        let fixed = self.fixed.as_ref()?;
        let condition = format!(
            "启动前设置 {}（带前缀的构建使用对应环境变量）。{}",
            fixed.startup, self.action
        );
        Some((condition, &fixed.observe))
    }
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
struct LegacyCase {
    condition_any: Vec<String>,
    observe_any: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    exclude_condition: Vec<String>,
}

impl LegacyCase {
    fn matches(&self, condition: &str, observe: &str) -> bool {
        let contains = |text: &str, options: &[String]| {
            let words = tokens(text);
            options.iter().any(|term| {
                if term.split_once([':', '=']).is_some_and(|(key, value)| {
                    identifier(key) && matches!(value, "true" | "false")
                }) {
                    // A legacy condition can explicitly rule out a boolean
                    // flag, including one nested in an environment assignment.
                    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
                    text.match_indices(term.as_str()).any(|(i, _)| {
                        if text[..i].ends_with(word) || text[i + term.len()..].starts_with(word) {
                            return false;
                        }
                        let prefix = text[..i].trim_end();
                        let prefix = prefix.strip_suffix('=').map_or(prefix, |lhs| {
                            lhs.trim_end().trim_end_matches(word).trim_end()
                        });
                        !["非", "不设", "未设", "不设置", "未设置", "不使用", "未使用"]
                            .iter()
                            .any(|marker| prefix.ends_with(marker))
                    })
                } else if identifier(term) {
                    words.contains(term.as_str())
                } else {
                    text.contains(term)
                }
            })
        };
        contains(condition, &self.condition_any)
            && !contains(condition, &self.exclude_condition)
            && contains(observe, &self.observe_any)
    }
}

#[derive(Deserialize, Serialize, Debug)]
struct Group {
    #[serde(default)]
    requires: Option<String>,
    #[serde(default)]
    entry: Option<String>,
    #[serde(default)]
    compare: Option<String>,
    #[serde(default)]
    experiment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cases: Option<Cases>,
    terms: Vec<String>,
    edges: Vec<[String; 2]>,
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
struct Probe {
    case_id: String,
    call: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guard: Option<String>,
    topic: String,
    question: String,
    observe: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum FrontierStop {
    EditionFull,
    ProbeLimit,
    NoWholeFunctionFits,
}

// Missing in legacy books. Replay their original probe order before
// applying the current admission rules to a new volume.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum FrontierPolicy {
    WholeDefinitions,
    PointerStores,
    ForwardingPaths,
    ResultPaths,
}

impl FrontierPolicy {
    fn follows_calls(self) -> bool {
        matches!(self, Self::ForwardingPaths | Self::ResultPaths)
    }

    fn includes_stores(self) -> bool {
        matches!(self, Self::PointerStores) || self.follows_calls()
    }
}

#[derive(Deserialize, Serialize, Debug, Default)]
pub(super) struct Route {
    #[serde(skip)]
    layouts: operation::Layouts,
    #[serde(skip)]
    legacy_calls: Vec<operation::Deferred>,
    #[serde(skip)]
    ancestors: Vec<operation::Lesson>,
    #[serde(default, skip_serializing_if="Vec::is_empty")]
    operation: Vec<operation::Lesson>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deferred_calls: Vec<operation::Deferred>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_definitions: Vec<operation::Pending>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    forwarded: BTreeMap<String, Vec<Source>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frontier_policy: Option<FrontierPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    volume: Option<Volume>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    followup_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    later_starts: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frontier_stop: Option<FrontierStop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    continuation: Option<operation::Preview>,
    // Search hints only. These implementations need not be active in the same build.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    boolean_callees: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    inferred: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    probes: BTreeMap<String, Probe>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    checkpoints: Vec<checkpoints::Checkpoint>,
    scanned: usize,
    skipped_files: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    skipped_paths: BTreeMap<String, String>,
    omitted_definitions: usize,
    groups: Vec<Group>,
    unresolved: Vec<String>,
}

/// Scope of a pinned graph traversal. This counts caller/target pairs, not
/// dynamic calls or uncovered lines. Keep it separate from model prose.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct SourceScope {
    scanned_files: usize,
    skipped_files: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    skipped_paths: BTreeMap<String, String>,
    planned_symbols: BTreeSet<String>,
    deferred_calls: Vec<operation::Deferred>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_definitions: Vec<operation::Pending>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    forwarded: BTreeMap<String, Vec<Source>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frontier_policy: Option<FrontierPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    volume: Option<Volume>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    followup_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    later_starts: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frontier_stop: Option<FrontierStop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    continuation: Option<operation::Preview>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct Volume {
    parent: String,
    number: usize,
    // Qualified references never enter the local task DAG.
    links: BTreeMap<String, Vec<String>>,
}

impl SourceScope {
    pub(super) fn can_continue(&self) -> bool {
        self.skipped_files == 0
            && self.pending_definitions.iter().any(|d| !d.state_only)
            && self.continuation.as_ref().is_none_or(operation::Preview::has_next)
    }

    pub(super) fn from_survey(survey: &Survey) -> Option<Self> {
        let route = survey.route.as_ref()?;
        if !fixed_operation(survey) {
            return None;
        }
        Some(Self {
            volume: route.volume.clone(),
            scanned_files: route.scanned,
            skipped_files: route.skipped_files,
            skipped_paths: route.skipped_paths.clone(),
            planned_symbols: operation::symbols_in_plan(survey),
            deferred_calls: route.deferred_calls.clone(),
            pending_definitions: route.pending_definitions.clone(),
            forwarded: route.forwarded.clone(),
            frontier_policy: route.frontier_policy,
            followup_start: route.followup_start,
            later_starts: route.later_starts.clone(),
            frontier_stop: route.frontier_stop,
            continuation: route.continuation.clone(),
        })
    }

    pub(super) fn summary(&self) -> String {
        let mut summary = format!(
            "源码范围为 {} 个函数。扫描了 {} 个候选文件，跳过 {} 个。另有 {} 组调用方与目标未单独展开。",
            self.planned_symbols.len(), self.scanned_files, self.skipped_files, self.deferred_calls.len()
        );
        if let Some(v) = &self.volume {
            let _ = write!(summary, "第 {} 卷，接续 {}。", v.number, v.parent);
        }
        if !self.forwarded.is_empty() {
            let _ = write!(summary, "其中 {} 篇沿转发路径定位实现，保留中间函数引文。", self.forwarded.len());
        }
        if self.frontier_policy.is_some() {
            for (reason, note) in [
                ("non_branching", "没有可独立讲解的顶层分支"),
                ("unsupported_body", "无法划分完整源码片段"),
                ("exceeds_volume", "超过单卷容量，需另行拆分"),
            ] {
                let count = self.deferred_calls.iter().filter(|d| d.reason == reason)
                    .map(|d| &d.callee).collect::<BTreeSet<_>>().len();
                if count > 0 {
                    let _ = write!(summary, "{} 个函数{}。", count, note);
                }
            }
        }
        if !self.pending_definitions.is_empty() {
            let _ = write!(summary, "其中 {} 个函数已定位，尚未展开。", self.pending_definitions.len());
            if self.pending_definitions.iter().all(|d| d.state_only) {
                summary.push_str("仅余指针写入，缺少独立成卷所需的分支。");
            }
            match self.frontier_stop {
                Some(FrontierStop::EditionFull) => summary.push_str("本卷篇数已达上限。"),
                Some(FrontierStop::ProbeLimit) => summary.push_str("本次候选函数检查已达上限。"),
                Some(FrontierStop::NoWholeFunctionFits) => summary.push_str("剩余篇幅不足以容纳完整函数。"),
                None => {}
            }
        }
        if let Some(preview) = &self.continuation {
            preview.describe(&mut summary);
        }
        summary
    }
}

// A case ID is local to a comparison. Never resolve the two sides
// independently: an article can cite several comparisons with shared IDs.
struct CasePair<'a> {
    group: &'a Group,
    main: &'a ExperimentCase,
    contrast: &'a ExperimentCase,
}

impl Route {
    // An uncited pair may explain a missing field, but cannot supply it.
    fn resolve_pair(
        &self, first: &str, second: &str, primary: &str, cited: impl Fn(&str) -> bool,
    ) -> Result<Option<CasePair<'_>>, &str> {
        if first.trim().is_empty() || second.trim().is_empty() || first == second {
            return Ok(None);
        }
        let mut missing = Vec::new();
        let mut found: Vec<CasePair<'_>> = Vec::new();
        for group in &self.groups {
            let (Some(name), Some(Cases::Structured([a, b]))) = (&group.compare, &group.cases) else {
                continue;
            };
            let (main, contrast) = if first == a.case_id && second == b.case_id {
                (a, b)
            } else if first == b.case_id && second == a.case_id {
                (b, a)
            } else {
                continue;
            };
            if !cited(name) {
                if group.has_fixed_pair() {
                    missing.push(name.as_str());
                }
                continue;
            }
            found.push(CasePair { group, main, contrast });
        }
        if let ([], [name]) = (found.as_slice(), missing.as_slice()) {
            return Err(name);
        }
        // Supporting citations may expose the very same recipe. Only the
        // unique primary comparison may break a tie, and only for equal facts.
        if found.len() > 1 {
            let first = &found[0];
            if found.iter().any(|p| p.main != first.main || p.contrast != first.contrast) {
                return Ok(None);
            }
            found.retain(|p| p.group.compare.as_deref() == Some(primary));
        }
        Ok(if found.len() == 1 { found.pop() } else { None })
    }

    fn selected_pair(&self, article: &Article) -> Option<CasePair<'_>> {
        let c = article.coverage.as_ref()?;
        let other = c.contrast.as_ref()?;
        self.resolve_pair(c.case_id.as_deref()?, other.case_id.as_deref()?, &article.source.symbol, |name| {
            sources(article).any(|s| s.symbol == name)
        }).ok()?
    }

    fn fixed_pair(&self, article: &Value) -> Result<Option<(&ExperimentCase, &ExperimentCase)>, &str> {
        let c = &article["coverage"];
        let (Some(first), Some(second)) =
            (c["case_id"].as_str(), c["contrast"]["case_id"].as_str())
        else {
            return Ok(None);
        };
        let primary = article["source"]["symbol"].as_str().unwrap_or_default();
        let pair = self.resolve_pair(first, second, primary, |name| {
            std::iter::once(&article["source"])
                .chain(article["supporting_sources"].as_array().into_iter().flatten())
                .any(|source| source["symbol"].as_str() == Some(name))
        })?;
        Ok(pair.filter(|p| p.group.has_fixed_pair()).map(|p| (p.main, p.contrast)))
    }

    pub(super) fn explain_missing_fields(&self, raw: &str, mut error: String) -> String {
        if !error.contains("missing field") {
            return error;
        }
        let Ok(value) = decode::<Value>(raw) else {
            return error;
        };
        for article in value["parts"].as_array().into_iter().flatten()
            .flat_map(|p| p["chapters"].as_array().into_iter().flatten())
            .flat_map(|c| c["articles"].as_array().into_iter().flatten())
            .take(24)
        {
            if let Err(name) = self.fixed_pair(article) {
                let key = article["key"].as_str().unwrap_or("?");
                error.push_str(&format!("。文章 {key} 的固定实验缺少 {name} 的调用点引文，无法自动补齐。请引用对应调用行，或移除这组编号并写明实际实验条件和观察点"));
            }
        }
        error
    }

    // Normalize writer drafts and staged coverage edits before validation.
    // Saved outlines and review receipts retain their strict deserializers.
    pub(super) fn expand_draft_experiment(&self, article: &mut Value) {
        let Ok(Some((main, contrast))) = self.fixed_pair(article) else {
            return;
        };
        fn fill(item: &mut Value, case: &ExperimentCase) {
            let Some(fields) = item.as_object_mut() else {
                return;
            };
            let Some((condition, observe)) = case.fixed_text() else {
                return;
            };
            // Preserve explicit events, including null and contradictory flags,
            // so that the ordinary contract check can reject them.
            fields
                .entry("expected")
                .or_insert_with(|| json!(case.expected));
            fields
                .entry("condition")
                .or_insert_with(|| json!(condition));
            fields.entry("observe").or_insert_with(|| json!(observe));
        }
        let c = &mut article["coverage"];
        fill(c, main);
        fill(&mut c["contrast"], contrast);
    }

    // Bind before hashing the draft. A model selects the case and expected
    // event, while the saved survey owns the steps for fixed cases.
    pub(super) fn bind_experiment(&self, article: &mut Article) {
        let fixed = self.fixed_experiments(article);
        let Some(c) = article.coverage.as_mut() else {
            return;
        };
        let Some(other) = c.contrast.as_mut() else {
            return;
        };
        for ((condition, observe), recipe) in [
            (&mut c.condition, &mut c.observe),
            (&mut other.condition, &mut other.observe),
        ].into_iter().zip(fixed) {
            if let Some((action, result)) = recipe {
                *condition = action;
                result.clone_into(observe);
            }
        }
    }

    pub(super) fn fixed_experiments(&self, article: &Article) -> [Option<(String, &str)>; 2] {
        let Some(pair) = self.selected_pair(article) else { return [None, None] };
        let Some(c) = article.coverage.as_ref() else { return [None, None] };
        if c.expected.as_ref() != Some(&pair.main.expected)
            || c.contrast.as_ref().and_then(|other| other.expected.as_ref()) != Some(&pair.contrast.expected)
        {
            return [None, None];
        }
        [pair.main.fixed_text(), pair.contrast.fixed_text()]
    }

    fn experiment_groups<'a>(&'a self, article: &Article) -> Vec<&'a Group> {
        self.groups
            .iter()
            .filter(|group| {
                matches!(group.cases, Some(Cases::Structured(_)))
                    && group
                        .compare
                        .as_ref()
                        .is_some_and(|name| sources(article).any(|s| s.symbol == *name))
            })
            .collect()
    }

    // Two articles can use the same fixed setup at distinct branch targets.
    pub(super) fn fixed_targets(
        &self,
        article: &Article,
        definitions: &Definitions<'_>,
    ) -> BTreeSet<(String, String)> {
        self.selected_pair(article)
            .into_iter()
            .map(|pair| pair.group)
            .filter(|group| group.has_fixed_pair() && group.check_contrast(article).is_ok())
            .flat_map(|group| group.cited_targets(article, definitions))
            .collect()
    }

    pub(super) fn experiment_context(
        &self, cwd: &Path, survey: &Survey, article: &Article, remaining: &mut usize,
    ) -> Option<Value> {
        let definitions = indexed_definitions(survey);
        let group = self.selected_pair(article).map(|p| p.group).or_else(|| {
            let groups = self.experiment_groups(article);
            let [only] = groups.as_slice() else { return None };
            Some(*only)
        })?;
        let target = group.compare.as_ref()?;
        // Only reconstruct an unambiguous chain recorded in this survey.
        let mut cursor = target;
        let mut path = Vec::new();
        while Some(cursor) != group.entry.as_ref() {
            let mut parents = group.edges.iter().filter(|[_, to]| to == cursor);
            let [parent, _] = parents.next()?;
            if parents.next().is_some() || path.len() == 12 {
                return None;
            }
            let [(file, _)] = definitions.get(parent.as_str())?.as_slice() else {
                return None;
            };
            path.push([file.to_string(), parent.clone()]);
            cursor = parent;
        }
        path.reverse();
        pinned_experiment_path(cwd, &survey.revision, &path, target, remaining)
    }

    // A branch with exactly one pinned pair needs no model-selected IDs,
    // predicted events or prose. Ignore incidental supporting citations only
    // when the sole promised comparison is the primary.
    fn batch_group(&self, article: &Article, goal: &str) -> Option<&Group> {
        let mut groups = self.experiment_groups(article);
        if groups.len() > 1 {
            let promised = self.promised(goal);
            groups.retain(|g| promised.iter().any(|p| std::ptr::eq(*p, *g)));
            if !matches!(groups.as_slice(), [g] if g.compare.as_ref() == Some(&article.source.symbol)) {
                return None;
            }
        }
        let [group] = groups.as_slice() else {
            return None;
        };
        Some(*group)
    }

    pub(super) fn fixed_batch_pair(&self, article: &Article, goal: &str) -> Option<Value> {
        let group = self.batch_group(article, goal)?;
        let Cases::Structured([first, second]) = group.cases.as_ref()? else {
            return None;
        };
        self.resolve_pair(&first.case_id, &second.case_id, &article.source.symbol, |name| {
            sources(article).any(|s| s.symbol == name)
        }).ok()??;
        let side = |case: &ExperimentCase| {
            let (condition, observe) = case.fixed_text()?;
            Some(json!({"case_id":case.case_id,"expected":case.expected,
                        "condition":condition,"observe":observe}))
        };
        let mut coverage = side(first)?;
        coverage["contrast"] = side(second)?;
        Some(coverage)
    }

    // A probe is a projection of a comparison already allocated in this
    // book. Neither a name match nor an unrelated profile activates it.
    pub(super) fn project_probes(
        &self,
        cwd: &Path,
        survey: &Survey,
        outline: &mut Outline,
        stages: &BTreeMap<String, Vec<String>>,
        fixed: &mut BTreeMap<String, Coverage>,
    ) {
        let defs = indexed_definitions(survey);
        let mut setups = BTreeMap::new();
        let mut counts = BTreeMap::new();
        for a in outline_articles(outline) {
            *counts.entry(a.source.symbol.clone()).or_insert(0usize) += 1;
            if let Some(c) = fixed.get(&a.key) {
                if let Some(other) = &c.contrast {
                    for (id, condition) in [
                        (&c.case_id, &c.condition),
                        (&other.case_id, &other.condition),
                    ] {
                        if let Some(id) = id {
                            setups
                                .entry(id.clone())
                                .and_modify(|v| *v = None)
                                .or_insert(Some(condition.clone()));
                        }
                    }
                }
            }
        }
        for a in outline
            .parts
            .iter_mut()
            .flat_map(|p| &mut p.chapters)
            .flat_map(|c| &mut c.articles)
        {
            let name = &a.source.symbol;
            if counts[name] != 1 {
                continue;
            }
            if let Some(c) = fixed.get(&a.key) {
                let mut groups = self.groups.iter().filter(|g| {
                    g.compare.as_ref() == Some(name) && g.has_fixed_pair()
                        && g.check_contrast(&Article {
                            coverage: Some(c.clone()),
                            ..a.clone()
                        }).is_ok()
                });
                if let (Some(group), None) = (groups.next(), groups.next()) {
                    if let Some((main, control)) = c.expected.as_ref()
                        .zip(c.contrast.as_ref().and_then(|other| other.expected.as_ref()))
                    {
                        a.title = format!("{name} 的分支条件与路径对照");
                        a.question = observation_question(name, &main.symbol, &control.symbol);
                        if main.symbol == control.symbol && main.executed != control.executed {
                            let outcome = |executed| if executed { "命中" } else { "未命中" };
                            a.title = format!("{name} 的命中与未命中");
                            a.question = format!(
                                "在 {name} 中，主实验是否{} {}，对照实验是否{}同一目标？",
                                outcome(main.executed), main.symbol, outcome(control.executed)
                            );
                        }
                        // The comparison may observe a downstream call, not a direct
                        // branch. Never publish only half of a newly inferred chain.
                        if let Some(extra) = observation_sources(
                            cwd, survey, &defs, a, &group.edges, [&main.symbol, &control.symbol],
                        ) {
                            a.supporting_sources.extend(extra);
                        }
                    }
                }
                continue;
            }
            let Some(probe) = self.probes.get(name) else {
                continue;
            };
            let Some(Some(condition)) = setups.get(&probe.case_id) else {
                continue;
            };
            let labels = &stages[&a.key];
            if labels.iter().any(|stage| stage == "branch")
                || !matches!(defs.get(name.as_str()).map(Vec::as_slice), Some([_]))
                || !call_sites(&defs, name, &probe.call)
                    .iter()
                    .any(|(path, line)| {
                        *path == a.source.path && (a.source.start..=a.source.end).contains(line)
                    })
            {
                continue;
            }
            if let Some(guard) = &probe.guard {
                let sites = call_sites(&defs, name, guard);
                let [(path, line)] = sites.as_slice() else {
                    continue;
                };
                if *path != a.source.path || *line > a.source.end {
                    continue;
                }
                if *line < a.source.start
                    && !a.supporting_sources.iter().any(|s| {
                        s.symbol == *name && s.path == *path && (s.start..=s.end).contains(line)
                    })
                {
                    if a.source.start - *line > MAX_EXCERPT
                        || a.supporting_sources.len() >= MAX_SUPPORTING_SOURCES
                    {
                        continue;
                    }
                    a.supporting_sources.push(Source {
                        start: *line,
                        end: a.source.start - 1,
                        ..a.source.clone()
                    });
                }
            }
            a.title = format!("{name} 的{}", probe.topic);
            a.question.clone_from(&probe.question);
            fixed.insert(
                a.key.clone(),
                Coverage {
                    condition: condition.clone(),
                    observe: probe.observe.clone(),
                    stages: labels.clone(),
                    case_id: None,
                    expected: None,
                    contrast: None,
                },
            );
        }
    }

    // A projected step shares only the setup. Its local observation may
    // still be corrected independently by the reviewer.
    pub(super) fn shared_setup(&self, article: &Article) -> bool {
        let Some(c) = &article.coverage else {
            return false;
        };
        let Some(probe) = self.probes.get(&article.source.symbol) else {
            return false;
        };
        c.contrast.is_none() && self.groups.iter().any(|g| {
            matches!(&g.cases, Some(Cases::Structured(cases)) if cases.iter().any(|case|
                case.case_id == probe.case_id && case.fixed_text().is_some_and(|(setup,_)| setup == c.condition)))
        })
    }

    // A projected step inherits a case, not every comparison with similar prose.
    pub(super) fn setup_owner<'a>(&self, outline: &'a Outline, article: &Article) -> Option<&'a str> {
        if !self.shared_setup(article) {
            return None;
        }
        let id = &self.probes.get(&article.source.symbol)?.case_id;
        let condition = &article.coverage.as_ref()?.condition;
        let mut owners = outline_articles(outline).filter(|owner| {
            let Some(c) = &owner.coverage else { return false };
            let Some(other) = &c.contrast else { return false };
            [(&c.case_id, &c.condition), (&other.case_id, &other.condition)]
                .into_iter().zip(self.fixed_experiments(owner))
                .any(|((case, setup), fixed)| case.as_ref() == Some(id)
                    && setup == condition && fixed.is_some_and(|(text, _)| text == *condition))
        });
        let owner = owners.next()?;
        owners.next().is_none().then_some(owner.key.as_str())
    }

    // Rebuild goals from the actual comparison owners. A chapter cannot
    // add an extra outcome (e.g. simultaneous mutually exclusive exits).
    pub(super) fn sync_goals(&self, outline: &mut Outline) {
        if self.probes.is_empty() {
            return;
        }
        for part in &mut outline.parts {
            let mut owners = Vec::new();
            for chapter in &mut part.chapters {
                let comparisons: Vec<_> = chapter
                    .articles
                    .iter()
                    .filter(|a| {
                        self.groups.iter().any(|g| {
                            g.has_fixed_pair()
                                && g.compare.as_ref() == Some(&a.source.symbol)
                                && g.check_contrast(a).is_ok()
                        })
                    })
                    .map(|a| a.source.symbol.as_str())
                    .collect();
                if !comparisons.is_empty() {
                    let names = comparisons.join("、");
                    chapter.goal = format!(
                        "沿本章调用路径，分别核对 {names} 的主实验与对照实验，说明触发条件如何改变执行路径和结果。"
                    );
                    owners.push(names);
                }
            }
            if !owners.is_empty() {
                part.goal = format!(
                    "结合源码和分组实验，解释 {} 的分支条件，并从各条路径的实际调用点核对结果。",
                    owners.join("、")
                );
            }
        }
    }

    // Allocate before slicing the plan. A primary comparison outranks a
    // supporting citation, even when it appears in a later batch. Reserve
    // both sides atomically, using the final validator's overlap rule.
    pub(super) fn allocate_pairs(
        &self,
        survey: &Survey,
        outline: &Outline,
        stages: &BTreeMap<String, Vec<String>>,
    ) -> Result<BTreeMap<String, Coverage>, String> {
        let goal = format!("{} {} {}", survey.topic, outline.title, outline.promise);
        let definitions = indexed_definitions(survey);
        let mut candidates = Vec::new();
        for article in outline_articles(outline) {
            let labels = &stages[&article.key];
            if !labels.iter().any(|s| s == "branch") {
                continue;
            }
            let Some(mut pair) = self.fixed_batch_pair(article, &goal) else { continue };
            let primary = self.batch_group(article, &goal)
                .is_some_and(|g| g.compare.as_ref() == Some(&article.source.symbol));
            pair["stages"] = json!(labels);
            let coverage: Coverage = serde_json::from_value(pair).map_err(|e| e.to_string())?;
            let mut filled = article.clone();
            filled.coverage = Some(coverage.clone());
            let targets = self.fixed_targets(&filled, &definitions);
            if primary || !targets.is_empty() {
                candidates.push((!primary, targets, &article.key, coverage));
            }
        }
        candidates.sort_by_key(|(secondary, targets, ..)| (*secondary, targets.is_empty()));
        let mut reserved = BTreeMap::<_, ExperimentTargets>::new();
        let mut owners = BTreeMap::new();
        for (_, targets, key, coverage) in candidates {
            let other = coverage.contrast.as_ref().ok_or("固定实验缺少对照")?;
            let sides = [
                (coverage.condition.trim().to_owned(), coverage.observe.trim().to_owned()),
                (other.condition.trim().to_owned(), other.observe.trim().to_owned()),
            ];
            if sides[0] == sides[1] {
                return Err(format!("文章 {key} 的固定实验配置两侧相同"));
            }
            if sides.iter().any(|side| reserved.get(side)
                .is_some_and(|prior| experiment_conflicts(prior, &targets))) {
                continue;
            }
            for side in sides {
                reserved.entry(side).or_default().extend(targets.iter().cloned());
            }
            owners.insert(key.clone(), coverage);
        }
        // Detect malformed fixed configuration before delegating any work.
        let fixed: Vec<_> = outline_articles(outline).filter_map(|a| {
            let coverage = owners.get(&a.key)?;
            let mut filled = a.clone();
            filled.coverage = Some(coverage.clone());
            Some(filled)
        }).collect();
        let mut failures = Vec::new();
        experiment_errors(None, fixed.iter().enumerate(), Some(survey), |_, _, e| failures.push(e));
        if !failures.is_empty() {
            return Err(failures.join("\n"));
        }
        Ok(owners)
    }

    pub(super) fn writer_cases(&self, article: &Article) -> Option<Value> {
        let cases: Vec<_> = self.experiment_groups(article).into_iter()
            .filter(|group| !group.has_fixed_pair())
            .filter_map(|group| group.cases.as_ref()).collect();
        (!cases.is_empty()).then(|| json!(cases))
    }

    pub(super) fn review_cases(&self, article: &Article) -> Option<Value> {
        if let Some(pair) = self.selected_pair(article) {
            return Some(json!([[pair.main, pair.contrast]]));
        }
        let cases = self
            .experiment_groups(article)
            .into_iter()
            .filter_map(|group| group.cases.as_ref())
            .collect::<Vec<_>>();
        (!cases.is_empty()).then(|| json!(cases))
    }

    fn promised(&self, text: &str) -> Vec<&Group> {
        let words = tokens(text);
        let mentions = |s: &str| {
            if identifier(s) {
                words.contains(s)
            } else {
                text.contains(s)
            }
        };
        let named = |group: &Group| group.terms.iter().any(|term| mentions(term));
        let aliases: BTreeSet<_> = self
            .groups
            .iter()
            .filter(|g| g.requires.is_none() && named(g))
            .flat_map(|g| &g.terms)
            .collect();
        self.groups
            .iter()
            .filter(|g| {
                named(g)
                    && g.requires
                        .as_ref()
                        .is_none_or(|name| mentions(name) || aliases.contains(name))
            })
            .collect()
    }

    // Retrying an unchanged draft cannot produce sources outside this survey.
    pub(super) fn check_scope(&self, goal: &str) -> Result<(), String> {
        let missing: Vec<_> = self
            .promised(goal)
            .iter()
            .flat_map(|g| &g.edges)
            .map(|[a, b]| format!("{a} -> {b}"))
            .filter(|edge| self.unresolved.contains(edge))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(format!(
            "当前调查范围无法确认主题要求的调用点 {}。请调整 paths 范围或收窄主题。",
            missing.join("、")
        ))
    }
}

// A fixed experiment can enter through a setter several hops above the
// branch. Require every configured edge in the pinned AST. Never infer a
// runtime outcome from the recipe, or present a partial chain as complete.
fn pinned_experiment_path(
    cwd: &Path, revision: &str, path: &[[String; 2]], target: &str, remaining: &mut usize,
) -> Option<Value> {
    if path.is_empty() || path.len() > 12 || *remaining == 0 { return None; }
    let mut files = BTreeMap::new();
    let mut steps = Vec::new();
    for (i, [file, name]) in path.iter().enumerate() {
        let callee = path.get(i + 1).map_or(target, |next| next[1].as_str());
        if !files.contains_key(file) {
            let raw = source_text(cwd, revision, file).ok()?;
            let sites = symbols::index(graph_language(file).ok()?, &raw).ok()?;
            files.insert(file, (raw, sites));
        }
        let (raw, sites) = files.get(file)?;
        let mut defs = sites.iter().filter(|s| s.kind == Kind::Definition && s.name == *name);
        let def = defs.next()?;
        if defs.next().is_some() { return None; }
        let mut calls = sites.iter().filter(|s| def.contains_call(s) && s.name == callee);
        let call = calls.next()?;
        if calls.next().is_some() || call.end - call.start >= MAX_EXCERPT { return None; }
        let start = call.start.saturating_sub(3).max(def.start);
        let code: Vec<_> = raw.lines().skip(start - 1).take(call.end - start + 1)
            .map(str::trim).collect();
        steps.push(json!({"path":file,"caller":name,"callee":callee,"start":start,"code":code}));
    }
    let cost = compact(&steps).ok()?.len() + ",\"experiment_path\":".len();
    *remaining = remaining.checked_sub(cost)?;
    Some(Value::Array(steps))
}

struct Node {
    path: String,
    name: String,
    start: usize,
    end: usize,
    calls: Vec<(usize, String)>,
}

pub(super) fn tokens(text: &str) -> BTreeSet<&str> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .collect()
}

// A call graph alone does not distinguish an unconditional call from a
// fallback. Only show whole numbered lines inside the caller. Merge adjacent
// windows and preserve the original call list even if the excerpt cannot fit.
fn call_context(
    raw: &str,
    caller: &Node,
    anchors: impl Iterator<Item = usize>,
    budget: &mut usize,
) -> Option<Value> {
    let mut selected = BTreeMap::new();
    let lines: Vec<_> = raw.lines().take(caller.end).collect();
    for line in anchors {
        let nearby = |i: usize| {
            let code = lines.get(i.checked_sub(1)?)?.trim();
            // Prefer nearby conditions and operations over
            // standalone comments, but always retain the actual call line.
            if i != line && (code.is_empty() || code.starts_with("//")
                || code.starts_with("/*") || code.starts_with("* ") || code == "*/")
            {
                return None;
            }
            Some((i, code))
        };
        let start = line.saturating_sub(7).max(caller.start);
        selected.extend((start..line).rev().filter_map(nearby).take(3));
        selected.extend((line..=(line + 5).min(caller.end)).filter_map(nearby).take(3));
    }
    if selected.is_empty() {
        return None;
    }
    let lines: Vec<_> = selected.into_iter().map(|(i, line)| format!("{i} {line}")).collect();
    let cost = compact(&lines).ok()?.len() + ",\"call_context\":".len();
    *budget = budget.checked_sub(cost)?;
    Some(json!(lines))
}

pub(super) fn history(cwd: &Path, revision: &str, parent: Option<&str>) -> Result<Vec<(String, Book)>, String> {
    let mut books = Vec::new();
    let mut seen = BTreeSet::new();
    let mut next = parent.map(str::to_owned);
    while let Some(id) = next {
        if !key(&id) || !seen.insert(id.clone()) {
            return Err("续卷需要有效且无循环的大纲 ID".into());
        }
        let book = snapshot(cwd, &id)?;
        if book.revision != revision {
            return Err(format!("大纲 {id} 与当前固定源码版本不同，无法续卷"));
        }
        let scope = book.source_scope.as_ref()
            .filter(|s| s.skipped_files == 0)
            .ok_or_else(|| format!("大纲 {id} 缺少完整索引或没有待展开函数"))?;
        // Explicit continuation can also revisit old books that had no
        // remaining branch candidates before forwarding was supported.
        let revisit = !scope.frontier_policy.is_some_and(FrontierPolicy::follows_calls)
            && scope.deferred_calls.iter().any(|d| d.reason == "non_branching");
        if !revisit && scope.pending_definitions.is_empty() {
            return Err(format!("大纲 {id} 没有待展开函数"));
        }
        if !revisit && scope.pending_definitions.iter().all(|d| d.state_only) {
            return Err(format!("大纲 {id} 仅余指针写入，缺少独立成卷所需的分支"));
        }
        next = scope.volume.as_ref().map(|v| v.parent.clone());
        books.push((id, book));
    }
    books.reverse();
    Ok(books)
}

pub(super) fn discover(
    cwd: &Path,
    revision: &str,
    paths: &[String],
    goal: &str,
    files: &mut BTreeMap<String, Value>,
    history: Vec<(String, Book)>,
) -> Result<Route, String> {
    let mut context_budget = MAX_CALL_CONTEXT_BYTES;
    let words = tokens(goal);
    let named_short = |n: &Node| n.end.saturating_sub(n.start) < 24 && words.contains(n.name.as_str());
    let mut route = Route::default();
    let mut nodes: Vec<Node> = Vec::new();
    let mut callbacks = Vec::new();
    let mut literal_calls = BTreeMap::<usize, BTreeSet<String>>::new();
    let mut methods = BTreeSet::new();
    let mut receiver_sites = BTreeMap::<usize, Vec<usize>>::new();
    let mut sources = index::Sources::new(cwd, revision);
    for path in paths {
        let raw = match sources.read(path) {
            Ok(raw) => raw,
            Err(reason) => {
                route.skipped_paths.insert(path.clone(), reason.into());
                continue;
            }
        };
        let language = graph_language(path)?;
        let sites = symbols::index(language, raw)?;
        route.scanned += 1;
        // AST preorder gives each call to the closest enclosing function.
        let mut stack: Vec<(usize, usize)> = vec![];
        for site in sites.iter() {
            while stack.last().is_some_and(|&(_, end)| end < site.byte_end()) {
                stack.pop();
            }
            match site.kind {
                Kind::Definition => {
                    if site.rust_receiver {
                        methods.insert(site.name.clone());
                    }
                    stack.push((nodes.len(), site.byte_end()));
                    nodes.push(Node {
                        path: path.clone(),
                        name: site.name.clone(),
                        start: site.start,
                        end: site.end,
                        calls: vec![],
                    });
                }
                Kind::Call => {
                    if let Some(&(i, _)) = stack.last() {
                        if site.rust_receiver {
                            receiver_sites.entry(i).or_default().push(nodes[i].calls.len());
                        }
                        nodes[i].calls.push((site.start, site.name.clone()));
                        if language == "c" && return_variants::boolean_argument(site, raw).is_some() {
                            literal_calls.entry(i).or_default().insert(site.name.clone());
                        }
                        if goal == DEFAULT_TOPIC && language == "c" {
                            callbacks.extend(address_arguments(site, raw)
                                .map(|name| (i, name.to_owned())));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    route.skipped_files = paths.len() - route.scanned;
    // Dispatch by receiver cannot resolve to a free function, even if both
    // have the same spelling. Filter before inferring routes and dependencies.
    // Keep the original site for bounded evidence, not as a traversal edge.
    let mut receiver_lines = BTreeMap::<usize, Vec<usize>>::new();
    for (i, positions) in receiver_sites {
        let mut positions = positions.into_iter().peekable();
        let mut index = 0;
        nodes[i].calls.retain(|(line, name)| {
            let receiver = positions.next_if_eq(&index).is_some();
            index += 1;
            if receiver && !methods.contains(name) {
                receiver_lines.entry(i).or_default().push(*line);
                return false;
            }
            true
        });
    }
    let mut by_name = BTreeMap::<&str, Vec<usize>>::new();
    for (i, n) in nodes.iter().enumerate() {
        by_name.entry(&n.name).or_default().push(i);
    }
    let resolve = |name: &str| by_name.get(name).filter(|v| v.len() == 1).map(|v| v[0]);
    if goal == DEFAULT_TOPIC && route.skipped_files == 0 {
        if let Some(group) = inference::discover(cwd, revision, &nodes, &by_name) {
            route.inferred = true;
            route.groups.push(group);
        }
    }
    let mut queue = VecDeque::new();
    // Keep distinct candidate definitions for explicit requests. Only
    // unambiguous calls may extend the traversal across files.
    let requested = requested_symbols(goal);
    for &name in &requested {
        if let Some(indices) = by_name.get(name) {
            queue.extend(indices.iter().copied().take(6));
        }
    }
    // Prefer unique connecting calls for explicitly named endpoints.
    // They guide evidence selection without imposing a fixed experiment.
    let mut connections = BTreeSet::new();
    if route.skipped_files == 0 {
        for pair in requested.windows(2) {
            if let Some(edges) = inference::bridge(&nodes, &by_name, pair[0], pair[1]) {
                queue.extend(edges.iter().filter_map(|[from, _]| resolve(from)));
                connections.extend(edges);
            }
        }
    }
    if route.inferred {
        queue.extend(route.groups.iter().flat_map(inference::terminals).filter_map(|s| resolve(s)));
    }
    for group in &route.groups {
        for [name, callee] in &group.edges {
            if let Some(i) =
                resolve(name).filter(|&i| nodes[i].calls.iter().any(|(_, c)| c == callee))
            {
                queue.push_back(i);
            } else {
                route.unresolved.push(format!("{name} -> {callee}"));
            }
        }
    }
    for name in words.iter().copied().chain(["main", "run", "start"]) {
        if let Some(i) = resolve(name).filter(|&i| inference::production(&nodes[i].path)) {
            queue.push_back(i)
        }
    }
    let mut links = vec![vec![]; nodes.len()];
    let mut reverse = vec![vec![]; nodes.len()];
    for (i, n) in nodes.iter().enumerate() {
        for (_, callee) in &n.calls {
            if let Some(j) = resolve(callee) {
                links[i].push(j);
                reverse[j].push(i);
            }
        }
    }
    if queue.is_empty() && goal == DEFAULT_TOPIC {
        // Source files already follow survey relevance order. Start from
        // production roots with a second hop, not the first helper in a file.
        // These are navigation seeds only, never mandatory experiment paths.
        // A forwarding function may pass the slower implementation by
        // address. Reserve evidence for all three definitions, but never
        // turn the function pointer into an unconditional call edge.
        let mut wrappers = BTreeSet::new();
        for (i, callback) in callbacks {
            let n = &nodes[i];
            let ([callee], Some(target)) = (links[i].as_slice(), resolve(&callback)) else {
                continue;
            };
            if n.calls.len() == 1 && resolve(&n.name) == Some(i)
                && inference::production(&n.path) && n.path == nodes[target].path
                && wrappers.insert(i)
            {
                if route.operation.is_empty() {
                    if let Some(plan) = operation::plan(n, &nodes[*callee], Some(&nodes[target]), &mut sources) {
                        route.operation = plan;
                    }
                }
                queue.extend([i, *callee, target]);
                if wrappers.len() == 4 { break; }
            }
        }
        let mut files_seen = BTreeSet::new();
        queue.extend(nodes.iter().enumerate().filter_map(|(i, n)| {
            (inference::production(&n.path) && resolve(&n.name) == Some(i)
                && reverse[i].iter().all(|&j| !inference::production(&nodes[j].path))
                && links[i].iter().any(|&j| !links[j].is_empty())
                && files_seen.insert(&n.path)).then_some(i)
        }).take(4));
    }
    if goal == DEFAULT_TOPIC && route.operation.is_empty() && route.groups.is_empty() {
        for &i in queue.iter().take(4) {
            let ([child], 1) = (links[i].as_slice(), nodes[i].calls.len()) else { continue; };
            if let Some(plan) = operation::plan(&nodes[i], &nodes[*child], None, &mut sources) {
                route.operation = plan;
                queue.push_front(*child);
                break;
            }
        }
    }
    for (number, (id, book)) in history.into_iter().enumerate() {
        // Replay on the same immutable index. Saved prose and pending rows
        // never supply executable edges, priority or source locations.
        route.frontier_policy = book.source_scope.as_ref().and_then(|s| s.frontier_policy);
        operation::expand(&mut route, &nodes, &by_name, &mut sources, &mut connections)?;
        operation::advance(&mut route, id, book, number + 2)?;
        queue.clear();
        connections.clear();
        route.groups.clear();
    }
    if !route.operation.is_empty() || route.volume.is_some() {
        route.frontier_policy = Some(FrontierPolicy::ResultPaths);
        let pinned = operation::expand(&mut route, &nodes, &by_name, &mut sources, &mut connections)?;
        if route.volume.is_some() && !route.operation.iter().any(|l| l.has_result()) {
            return Err("本轮未找到能完整容纳且覆盖返回路径的续卷，未生成新大纲".into());
        }
        for i in pinned.into_iter().rev() {
            queue.push_front(i);
        }
    }
    let mut context_candidates = Vec::new();
    let mut seen = BTreeSet::new();
    let mut fallback = 0;
    while seen.len() < MAX_ROUTE_DEFINITIONS {
        let i = if let Some(i) = queue.pop_front() {
            i
        } else {
            if fallback == nodes.len() {
                break;
            }
            fallback += 1;
            fallback - 1
        };
        let n = &nodes[i];
        if (files.len() >= MAX_ROUTE_FILES && !files.contains_key(&n.path)) || !seen.insert(i) {
            continue;
        }
        for name in literal_calls.remove(&i).into_iter().flatten() {
            if let Some(targets) = by_name.get(name.as_str()) {
                let paths = targets.iter().map(|&j| &nodes[j].path)
                    .filter(|p| inference::production(p) && graph_language(p).ok() == Some("c"))
                    .cloned().collect::<BTreeSet<_>>();
                if !paths.is_empty() && paths.len() <= 8 {
                    route.boolean_callees.insert(name, paths.into_iter().collect());
                }
            }
        }
        let file = files
            .entry(n.path.clone())
            .or_insert_with(|| json!({"backend":"code_graph","result":{"definitions":[]}}));
        let important = |s: &str| {
            route
                .groups
                .iter()
                .flat_map(|g| &g.edges)
                .chain(&connections)
                .any(|[a, b]| a == &n.name && b == s)
        };
        let calls: Vec<_> = n
            .calls
            .iter()
            .filter(|(_, s)| important(s) || resolve(s).is_some())
            .collect();
        // Preserve one site per required callee before repeated calls consume
        // the display budget. Prefer remaining required sites next.
        let mut required = BTreeSet::new();
        let (mut calls, mut rest): (Vec<_>, Vec<_>) = calls
            .into_iter()
            .partition(|(_, s)| important(s) && required.insert(s.as_str()));
        rest.sort_by_key(|(_, name)| !important(name));
        calls.extend(rest);
        calls.truncate(MAX_CALLS_PER_DEFINITION);
        let receivers = receiver_lines.get(&i).map(Vec::as_slice).unwrap_or_default();
        let omitted = n.calls.len() - calls.len() + receivers.len();
        let definitions = file["result"]["definitions"]
            .as_array_mut()
            .expect("graph definitions");
        let mut definition = json!({
            "path":n.path,"symbol":n.name,"start":n.start,"end":n.end,
            "calls":calls,"omitted_calls":omitted
        });
        let show_calls = goal == DEFAULT_TOPIC && route.groups.is_empty();
        if !required.is_empty() || (show_calls && !calls.is_empty()) {
            if let Some(raw) = sources.get(&n.path) {
                let anchors = calls.iter()
                    .filter(|(_, s)| show_calls || important(s))
                    .map(|(line, _)| *line);
                if let Some(lines) = call_context(raw, n, anchors, &mut context_budget) {
                    definition["call_context"] = lines;
                }
            }
        }
        // Without a pinned route, names and signatures alone cannot tell
        // the planner which operation a leaf performs. Keep all its lines
        // or none, within the same shared budget as call-site windows.
        if route.groups.is_empty() && named_short(n) && resolve(&n.name) == Some(i) {
            if let Some(raw) = sources.get(&n.path) {
                if let Some(lines) = call_context(raw, n, n.start..=n.end, &mut context_budget) {
                    definition["call_context"] = lines;
                }
            }
        }
        if route.groups.is_empty() && definition.get("call_context").is_none()
            && ((!receivers.is_empty() && n.end.saturating_sub(n.start) < 24)
                || (calls.is_empty() && n.end.saturating_sub(n.start) < 8))
        {
            context_candidates.push((receivers.is_empty(), i, definitions.len()));
        }
        definitions.push(definition);
        for &next in links[i].iter().chain(&reverse[i]) {
            if goal != DEFAULT_TOPIC || inference::production(&nodes[next].path) {
                queue.push_back(next);
            }
        }
    }
    // Give requested definitions and required edges first use of the shared
    // budget. Then show complete short bodies, prioritizing receiver calls
    // whose bare name would otherwise suggest a spurious dependency.
    context_candidates.sort_by_key(|&(leaf, _, _)| leaf);
    for (_, i, index) in context_candidates {
        let n = &nodes[i];
        if let Some(raw) = sources.get(&n.path) {
            if let Some(lines) = call_context(raw, n, n.start..=n.end, &mut context_budget) {
                files.get_mut(&n.path).unwrap()["result"]["definitions"][index]["call_context"] = lines;
            }
        }
    }
    route.omitted_definitions = nodes.len() - seen.len();
    for [name, callee] in route.groups.iter().flat_map(|group| &group.edges) {
        if resolve(name).is_some_and(|i| !seen.contains(&i)) {
            let edge = format!("{name} -> {callee}");
            if !route.unresolved.contains(&edge) {
                route.unresolved.push(edge);
            }
        }
    }
    // The preview consumes only the private index caches after this
    // volume's visible file inventory and dependency graph are complete.
    route.continuation = operation::preview(&mut route, &nodes, &by_name, &mut sources);
    Ok(route)
}

impl Group {
    fn has_fixed_pair(&self) -> bool {
        matches!(&self.cases, Some(Cases::Structured(cases)) if cases.iter().all(|c| c.fixed.is_some()))
    }

    fn cited_targets(
        &self,
        article: &Article,
        definitions: &Definitions<'_>,
    ) -> BTreeSet<(String, String)> {
        self.edges
            .iter()
            .filter(|[caller, callee]| {
                self.compare.as_ref() == Some(caller)
                    && cites_call(article, caller, &call_sites(definitions, caller, callee))
            })
            .map(|[caller, callee]| (caller.clone(), callee.clone()))
            .collect()
    }

    // A fixed recipe owns both the setup and the expected observation.
    // Neither a recipe nor model prose is proof of an actual run.
    fn check_contrast(&self, article: &Article) -> Result<(), Option<Value>> {
        let cases = match &self.cases {
            Some(Cases::Structured(cases)) => Some(cases),
            _ => None,
        };
        let error = |field: &str, code: &str, expected: Value, actual: Value| {
            cases.map(|_| {
                json!({"article":article.key,"field":field,"code":code,
                "expected":expected,"actual":actual,"retryable":true})
            })
        };
        let c = article.coverage.as_ref().ok_or(None)?;
        if !c.stages.iter().any(|s| s == "branch") {
            return Err(error(
                "coverage.stages",
                "MISSING_BRANCH",
                json!("branch"),
                json!(c.stages),
            ));
        }
        let other = c.contrast.as_ref().ok_or_else(|| {
            error(
                "coverage.contrast",
                "MISSING_CONTRAST",
                json!("object"),
                Value::Null,
            )
        })?;
        match &self.cases {
            None => Ok(()),
            Some(Cases::Legacy([a, b])) => {
                let paired = |x: &LegacyCase, y: &LegacyCase| {
                    x.matches(&c.condition, &c.observe)
                        && y.matches(&other.condition, &other.observe)
                };
                (paired(a, b) || paired(b, a)).then_some(()).ok_or(None)
            }
            Some(Cases::Structured([a, b])) => {
                let (first, second) = match c.case_id.as_deref() {
                    Some(id) if id == a.case_id => (a, b),
                    Some(id) if id == b.case_id => (b, a),
                    _ => {
                        return Err(error(
                            "coverage.case_id",
                            "CASE_MISMATCH",
                            json!([a.case_id, b.case_id]),
                            json!(c.case_id),
                        ));
                    }
                };
                if other.case_id.as_ref() != Some(&second.case_id) {
                    return Err(error(
                        "coverage.contrast.case_id",
                        "CASE_MISMATCH",
                        json!([second.case_id]),
                        json!(other.case_id),
                    ));
                }
                for (field, case, actual) in [
                    ("coverage.expected", first, &c.expected),
                    ("coverage.contrast.expected", second, &other.expected),
                ] {
                    let Some(actual) = actual else {
                        return Err(error(
                            field,
                            "MISSING_EXPECTED",
                            json!(case.expected),
                            Value::Null,
                        ));
                    };
                    if actual.symbol != case.expected.symbol {
                        return Err(error(
                            &format!("{field}.symbol"),
                            "SYMBOL_MISMATCH",
                            json!(case.expected.symbol),
                            json!(actual.symbol),
                        ));
                    }
                    if actual.executed != case.expected.executed {
                        return Err(error(
                            &format!("{field}.executed"),
                            "EXECUTION_MISMATCH",
                            json!(case.expected.executed),
                            json!(actual.executed),
                        ));
                    }
                }
                for (prefix, case, condition, observe) in [
                    ("coverage", first, &c.condition, &c.observe),
                    (
                        "coverage.contrast",
                        second,
                        &other.condition,
                        &other.observe,
                    ),
                ] {
                    let Some((action, result)) = case.fixed_text() else {
                        continue;
                    };
                    for (field, required, text) in [
                        ("condition", action.as_str(), condition),
                        ("observe", result, observe),
                    ] {
                        if text != required {
                            return Err(error(
                                &format!("{prefix}.{field}"),
                                "FIXED_EXPERIMENT_MISMATCH",
                                json!(required),
                                json!(text),
                            ));
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

fn sources(article: &Article) -> impl Iterator<Item = &Source> {
    std::iter::once(&article.source).chain(&article.supporting_sources)
}

// Track identity separately from feedback text. Fixing one branch must
// never conceal the loss of another one with the same caller.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Gap {
    EntryStage,
    DeclaredCase(String),
    Experiment(String),
    Definition(String),
    Call(String, String),
    Contrast(String, String),
}

// Rebuild authority from the pinned survey, never from model-supplied keys
// or human-readable verdict text.
#[derive(Clone, Default)]
pub(super) struct Gaps {
    entry_call: Option<(String, Source)>,
    call_messages: Vec<(String, usize)>,
    messages: Vec<String>,
    issues: BTreeSet<Gap>,
    edits: BTreeSet<String>,
    source_edits: BTreeSet<String>,
    missing: BTreeSet<String>,
}

impl Gaps {
    // A repair may quote more than 24 lines around one open call.
    // Narrow only within the submitted interval, never by symbol alone.
    pub(super) fn focus_call(&self, cwd: &Path, survey: &Survey, source: &mut Source) {
        if source.end.saturating_sub(source.start) < MAX_EXCERPT {
            return;
        }
        if let Some((focused, _)) = self.gap_call(cwd, survey, source) {
            *source = focused;
        }
    }

    fn gap_call(&self, cwd: &Path, survey: &Survey, source: &Source) -> Option<(Source, &str)> {
        let mut targets = self.issues.iter().filter_map(|gap| match gap {
            Gap::Call(name, target) | Gap::Contrast(name, target) if name == &source.symbol => {
                Some(target)
            }
            _ => None,
        });
        let target = targets.next()?;
        if targets.next().is_some() || indexed_definition(survey, source).is_none() {
            return None;
        }
        // A repeated call is unambiguous only when every occurrence fits
        // inside the submitted range and the same verified excerpt.
        let call = verified_call_window(
            cwd,
            survey,
            &indexed_definitions(survey),
            &source.path,
            &source.symbol,
            std::iter::once(target.as_str()),
        )?;
        if call.start < source.start || call.end > source.end {
            return None;
        }
        let mut source = source.clone();
        if source.end - source.start < MAX_EXCERPT {
            return Some((source, target));
        }
        let padding = (MAX_EXCERPT - (call.end - call.start)) / 2;
        source.start = call
            .start
            .saturating_sub(padding)
            .clamp(source.start, source.end - (MAX_EXCERPT - 1));
        source.end = source.start + MAX_EXCERPT - 1;
        source.definition = None;
        Some((source, target))
    }

    // A prose summary is never evidence. For an insertion only, promote
    // the first submitted citation if every supplied source proves the next
    // hop of one uninterrupted chain of outstanding calls, in that order.
    pub(super) fn recover_insertion_sources(
        &self,
        cwd: &Path,
        survey: &Survey,
        raw: &str,
    ) -> Option<String> {
        let mut patch: Value = decode_patch(raw).ok()?;
        let items = patch.get_mut("insertions")?.as_array_mut()?;
        if items.len() > MAX_BOOK_ARTICLES {
            return None;
        }
        let mut changed = false;
        for item in items {
            let article = item.get_mut("article")?;
            // A single legal key is an unambiguous one-item dependency.
            // Existence and order are still checked on the assembled graph.
            for field in ["after", "write_after"] {
                if let Some(id) = article.get(field).and_then(Value::as_str).filter(|id| key(id)) {
                    article[field] = json!([id]);
                    changed = true;
                }
            }
            if !article.get("source")?.is_string() {
                continue;
            }
            let supplied = article.get("supporting_sources")?.as_array()?;
            if !(1..=MAX_SUPPORTING_SOURCES).contains(&supplied.len()) {
                return None;
            }
            let mut chain = Vec::new();
            let mut next = None;
            for value in supplied {
                let source: Source = serde_json::from_value(value.clone()).ok()?;
                if next.is_some_and(|name: &str| name != source.symbol) {
                    return None;
                }
                let (citation, target) = self.gap_call(cwd, survey, &source)?;
                chain.push(citation);
                next = Some(target);
            }
            article["source"] = json!(chain[0]);
            article["supporting_sources"] = json!(&chain[1..]);
            changed = true;
        }
        changed.then(|| patch.to_string())
    }

    // When the only missing evidence is a single, pinned entry call,
    // a writer may promote it to primary without rewriting prior sources.
    pub(super) fn entry_update(&self, article: &Article, proposed: &Source) -> Option<Vec<Source>> {
        let (key, entry) = self.entry_call.as_ref()?;
        if self.issues.len() != 1 || article.key != *key || entry.citation() != proposed.citation()
            || article.supporting_sources.len() >= MAX_SUPPORTING_SOURCES
            || !article.coverage.as_ref()?.stages.iter().any(|s| s == "entry")
        {
            return None;
        }
        Some(sources(article).cloned().collect())
    }

    fn verdict(&self) -> Result<(), String> {
        if self.messages.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "链路缺口\n剩余缺口数 {}\n{}",
                self.issues.len(),
                self.messages.join("\n")
            ))
        }
    }

    // A partially corrected draft is only a checkpoint. CheckOutline and
    // SaveOutline still require every issue to be resolved.
    pub(super) fn validate_progress(
        &self,
        survey: &Survey,
        outline: &Outline,
        original_draft: &str,
        changed: &BTreeSet<String>,
    ) -> Result<(), String> {
        // Removing the branch label would hide an experiment even though
        // another article can still satisfy the book-wide branch requirement.
        for article in outline_articles(outline).filter(|a| changed.contains(&a.key)) {
            if self.issues.contains(&Gap::Experiment(article.key.clone()))
                && !article
                    .coverage
                    .as_ref()
                    .is_some_and(|c| c.stages.iter().any(|s| s == "branch") && c.contrast.is_some())
            {
                return Err(format!(
                    "文章 {} 需保留 branch 并补全 contrast",
                    article.key
                ));
            }
        }
        let next = gaps(survey, outline)?;
        let improved = next.issues.len() < self.issues.len() && next.issues.is_subset(&self.issues);
        let unfinished = outline_articles(outline)
            .filter(|a| changed.contains(&a.key))
            .any(|a| {
                next.edits.contains(&a.key) || sources(a).any(|s| next.missing.contains(&s.symbol))
            });
        if !improved || unfinished {
            return next.verdict();
        }
        // Only outstanding citations allow another insertion. Preserve stages
        // already covered, and require all stages on the last source batch.
        let original: Outline = decode(original_draft)?;
        if next.missing.is_empty() || !missing_stages(outline).is_subset(&missing_stages(&original))
        {
            validate_stages(outline, None)?;
        }
        // A batch can close a gap while slipping in a redundant article. Undo
        // each change in isolation: at least one resolved gap must reopen.
        // This only scans the in-memory survey (at most 24 articles).
        if changed.len() > 1 {
            for key in changed {
                let prior = outline_articles(&original).find(|a| a.key == *key);
                let reverted = outline_articles(outline)
                    .filter_map(|a| if a.key == *key { prior } else { Some(a) })
                    .collect();
                let without = gaps_for(survey, outline, reverted)?;
                if !self
                    .issues
                    .difference(&next.issues)
                    .any(|issue| without.issues.contains(issue))
                {
                    return Err(format!(
                        "文章 {key} 的变动未独立解决本轮缺口，请移除重复补篇或无关修改"
                    ));
                }
            }
        }
        Ok(())
    }

    // Keep every missing edge of a caller in the same request. An edit
    // must close all outstanding calls on its article, so never split
    // callers already cited together. The full report remains the gate.
    fn call_batch(&self, selected: &[&Article]) -> Option<Self> {
        if self.missing.len() <= 3 || self.call_messages.len() != self.messages.len()
            || !self.issues.iter().all(|g| matches!(g, Gap::Call(..)))
        {
            return None;
        }
        let mut batch = Self::default();
        for (caller, _) in &self.call_messages {
            if batch.missing.len() >= 3 {
                break;
            }
            batch.missing.insert(caller.clone());
            loop {
                let before = batch.missing.len();
                for a in selected {
                    if sources(a).any(|s| batch.missing.contains(&s.symbol)) {
                        batch.allow_source_edit(a);
                        batch.missing.extend(sources(a).filter(|s| self.missing.contains(&s.symbol))
                            .map(|s| s.symbol.clone()));
                    }
                }
                if before == batch.missing.len() { break; }
            }
        }
        if batch.missing == self.missing {
            return None;
        }
        for (caller, index) in &self.call_messages {
            if batch.missing.contains(caller) {
                batch.messages.push(self.messages[*index].clone());
            }
        }
        Some(batch)
    }

    pub(super) fn prompt(
        &self,
        survey: &Survey,
        outline: &Outline,
        selected: &[&Article],
    ) -> Result<String, String> {
        if let Some(batch) = self.call_batch(selected) {
            let scoped: Vec<_> = selected.iter().copied()
                .filter(|a| batch.edits.contains(&a.key)).collect();
            return batch.prompt(survey, outline, &scoped);
        }
        let order = outline_articles(outline)
            .map(|a| (&a.key, &a.title, &a.after))
            .collect::<Vec<_>>();
        let mut names = self.missing.clone();
        names.extend(
            selected
                .iter()
                .flat_map(|a| sources(a))
                .map(|s| s.symbol.clone()),
        );
        let mut definitions = vec![];
        for file in survey.files.values() {
            for d in file["result"]["definitions"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if d["symbol"].as_str().is_some_and(|s| names.contains(s)) {
                    definitions.push(d);
                }
            }
        }
        let groups = survey
            .route
            .iter()
            .flat_map(|r| &r.groups)
            .filter(|g| g.compare.as_ref().is_some_and(|n| names.contains(n)))
            .collect::<Vec<_>>();
        let missing = missing_stages(outline);
        let stage_hint = if missing.is_empty() {
            String::new()
        } else if self.missing.is_empty() {
            format!(
                "仍缺阶段 {}。请在本批补齐，entry 必须在第一篇。",
                missing.into_iter().collect::<Vec<_>>().join("、")
            )
        } else {
            format!(
                "仍缺阶段 {}。分批时保留已覆盖阶段，最迟在补齐最后一处源码引文时补齐全部阶段。第一篇补入入口调用点时必须同时标注 entry。",
                missing.into_iter().collect::<Vec<_>>().join("、")
            )
        };
        let insert = if self.missing.is_empty() && !self.source_edits.is_empty() {
            "本轮不插入新篇。仅对引文重叠的待修篇收窄引文和对应问题，保留其尚未覆盖的调用点。"
        } else if self.missing.is_empty() {
            "本轮只修订实验，articles 每项只填 key 和 coverage 中要修改的字段，不得插入新篇或改动原篇内容。"
        } else {
            r#"缺少机制时可只补篇并传 articles 空数组。顶层传 "insertions":[{"article":{"key":"新篇key","title":"标题","question":"问题","source":{"path":"路径","symbol":"符号","start":1,"end":1},"supporting_sources":[],"coverage":{"stages":["state"],"condition":"条件","observe":"观察结果"}}}]。每处引文连续 1–24 行。引擎根据调用图与阅读依赖安排位置和先修。branch 另含 contrast 对象，给出不同的 condition 和 observe。"#
        };
        let entry_hint = self.entry_call.as_ref().and_then(|(_, site)| {
            let first = outline_articles(outline).next()?;
            self.entry_update(first, site)?;
            Some(format!("本轮只缺第一篇的入口调用点。如修订原篇，source 使用 {}，引擎保留原有全部引文，省略 supporting_sources 和 add_sources，只修改必要的标题、问题和实验。", json!(site)))
        }).unwrap_or_default();
        Ok(format!(
            "仅修订链路缺口。{entry_hint}coverage 逐字段合并，追加引文用 add_sources，supporting_sources 将替换全部辅助引文。合计不超过 {MAX_SUPPORTING_SOURCES} 处。尽量一次补齐。缺口较多时可分批提交，每批必须完整解决所改文章涉及的缺口，不能新增缺口或删去 branch 标签。每篇变动至少独立解决一项缺口，不要重复补篇。保留书名、承诺、章节和原篇顺序。只返回 JSON 补丁。articles 仅列实际修改的待修原篇，填 key 和有变化的字段（title、question、source、supporting_sources、coverage）。只有配置了 case_id 的 compare 引文才可填写结构化实验。若 cases 有 case_id，coverage 与 coverage.contrast 各复制不同的 case_id。两侧都有 fixed 时只需编号和 stages，引擎补齐缺失的 expected、condition 和 observe。其余用例还须复制对应 expected 对象，按 action 写 condition，按 expected 写 observe。无编号时参照旧规则的匹配条件和排除项，只用 condition 和 observe 两个字符串描述实验。{insert}{stage_hint}\n缺口清单\n{}\n主题和全书目标\n{}\n原篇顺序和阅读依赖\n{}\n可修订原篇\n{}\n其中仅可修改 coverage 的原篇 key\n{}\n新篇须引用的缺失符号（每篇至少一项）\n{}\n固定版本相关定义与对照要求\n{}",
            self.messages.join("\n"),
            compact(&(&survey.topic, &outline.title, &outline.promise))?,
            compact(&order)?,
            compact(&selected)?,
            compact(
                &self
                    .edits
                    .difference(&self.source_edits)
                    .collect::<Vec<_>>()
            )?,
            compact(&self.missing)?,
            compact(&(definitions, groups))?
        ))
    }

    pub(super) fn coverage_only(&self, key: &str) -> bool {
        !self.source_edits.contains(key)
    }

    fn allow_source_edit(&mut self, article: &Article) {
        self.edits.insert(article.key.clone());
        self.source_edits.insert(article.key.clone());
    }

    pub(super) fn validate_insertions(&self, items: &[Insertion]) -> Result<(), String> {
        for item in items {
            if !sources(&item.article).any(|s| self.missing.contains(&s.symbol)) {
                return Err(format!(
                    "新增文章 {} 未引用本轮缺失的符号",
                    item.article.key
                ));
            }
        }
        Ok(())
    }
}

pub(super) fn check_repairable_gaps(survey: &Survey, outline: &Outline) -> Result<(), String> {
    let report = gaps(survey, outline)?;
    if report.missing.is_empty() && !report.issues.contains(&Gap::EntryStage) {
        return Ok(());
    }
    report.verdict()
}

pub(super) fn check(survey: &Survey, outline: &Outline) -> Result<(), String> {
    checkpoints::validate(survey, outline)?;
    gaps(survey, outline)?.verdict()
}

fn gaps(survey: &Survey, outline: &Outline) -> Result<Gaps, String> {
    gaps_for(survey, outline, outline_articles(outline).collect())
}

type Definitions<'a> = BTreeMap<&'a str, Vec<(&'a str, &'a Value)>>;

pub(super) fn indexed_definitions(survey: &Survey) -> Definitions<'_> {
    let mut definitions = BTreeMap::<&str, Vec<(&str, &Value)>>::new();
    for (path, file) in &survey.files {
        for d in file["result"]["definitions"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(name) = d["symbol"].as_str() {
                definitions.entry(name).or_default().push((path, d));
            }
        }
    }
    definitions
}

// Reuse a pinned blob across line and syntax checks in the same survey batch.
pub(super) struct ReferenceLines<'a> {
    cwd: Option<&'a Path>,
    pinned_files: BTreeMap<String, String>,
}

impl<'a> ReferenceLines<'a> {
    pub(super) fn new(cwd: Option<&'a Path>) -> Self {
        Self { cwd, pinned_files: BTreeMap::new() }
    }

    pub(super) fn pinned(&mut self, cwd: &Path, survey: &Survey, path: &str) -> Result<&str, String> {
        Ok(match self.pinned_files.entry(path.to_owned()) {
            std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::btree_map::Entry::Vacant(e) =>
                e.insert(source_text(cwd, &survey.revision, path)?),
        })
    }

    fn check(
        &mut self,
        survey: &Survey,
        source: &Source,
        path: &str,
        range: &str,
        suffix: &str,
    ) -> Option<String> {
        let cwd = self.cwd?;
        let target = (path == source.path)
            .then(|| argument_paths::write_target(suffix))
            .flatten();
        let content = match self.pinned(cwd, survey, path) {
            Ok(raw) => raw,
            Err(error) => return Some(format!("无法核对 {path} 的固定版本行号：{error}")),
        };
        let count = content.lines().count();
        let (start, end) = range.split_once(['-', '–', '—']).unwrap_or((range, range));
        let start = start.parse::<usize>().unwrap_or(0);
        let end = end.parse::<usize>().unwrap_or(0);
        if start == 0 || end < start || end > count {
            return Some(format!("引用 {path}:{range} 行号无效，固定版本范围为 1-{count}"));
        }
        argument_paths::write_evidence_error(content, source, start, end, target?)
    }
}

pub(super) static EXPERIMENT_FILE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"《([^《》:]+)》|([a-zA-Z0-9_./+-]+\.[a-zA-Z0-9_]+):([0-9]+(?:[-–—][0-9]+)?)").unwrap()
    });

// This context is not a new citation. Only show lines inside the indexed
// definition of the primary symbol; omit lines already in the main excerpt.
pub(super) fn experiment_lines(article: &Article, span: &Definition, survey: &Survey) -> BTreeSet<usize> {
    static LOCAL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"第\s*([0-9]+)(?:\s*[-–—至]\s*([0-9]+))?\s*行").unwrap()
    });
    let source = &article.source;
    let mut result = BTreeSet::new();
    for (_, text) in article.review_fields().filter(|(field, _)| field.starts_with("coverage.")) {
        // A bare line range in a single-file experiment can bridge the end
        // of a clipped branch. Include the nearby continuation so a reviewer
        // sees both outcomes, but never cross the indexed definition.
        if !EXPERIMENT_FILE.is_match(text) {
            for hit in LOCAL.captures_iter(text) {
                let Ok(lo) = hit[1].parse::<usize>() else { continue };
                let Ok(hi) = hit.get(2).map_or(&hit[1], |m| m.as_str()).parse::<usize>() else {
                    continue;
                };
                if lo < span.start || hi < lo || hi > span.end || hi - lo >= MAX_REPAIR_FUNCTION_LINES {
                    continue;
                }
                if lo > source.end && hi - source.end <= MAX_EXCERPT {
                    result.extend(source.end + 1..=span.end.min(source.end.saturating_add(MAX_EXCERPT)));
                } else {
                    result.extend((lo..=hi).filter(|n| !(source.start..=source.end).contains(n)));
                }
            }
        }
        for hit in EXPERIMENT_FILE.captures_iter(text) {
            let (Some(file), Some(range)) = (hit.get(2), hit.get(3)) else { continue };
            let name = file.as_str().strip_prefix("./").unwrap_or(file.as_str());
            if !Path::new(&source.path).ends_with(name)
                || (name.contains('/') && name != source.path)
                || survey.files.keys().any(|p| p != &source.path && Path::new(p).ends_with(name))
            {
                continue;
            }
            let range = range.as_str();
            let (lo, hi) = range.split_once(['-', '–', '—']).unwrap_or((range, range));
            let (Ok(lo), Ok(hi)) = (lo.parse::<usize>(), hi.parse::<usize>()) else { continue };
            if lo >= span.start && lo <= hi && hi <= span.end && hi - lo < MAX_REPAIR_FUNCTION_LINES {
                result.extend((lo..=hi).filter(|n| !(source.start..=source.end).contains(n)));
            }
        }
    }
    result
}

#[test]
fn local_experiment_ranges_show_the_clipped_branch_without_expanding_citations() {
    let survey: Survey = decode(r#"{"revision":"r","topic":"t","format":"md","files":{"a.c":{}}}"#).unwrap();
    let mut article: Article = decode(r#"{"key":"a","title":"分支","question":"何时返回？",
        "source":{"path":"a.c","symbol":"f","start":283,"end":304},
        "coverage":{"stages":["branch"],"condition":"比较阈值","observe":"在第 309–311 行返回"}}"#).unwrap();
    let span = Definition { start: 257, end: 320 };
    assert_eq!(experiment_lines(&article, &span, &survey), (305..=320).collect());
    for text in ["第 291 行", "第 318-321 行", "第 310-309 行", "其他 b.c:305 第 309 行"] {
        article.coverage.as_mut().unwrap().observe = text.into();
        assert!(experiment_lines(&article, &span, &survey).is_empty(), "{text}");
    }
}

// Treat only explicit file locators as citations. Dotted expressions in
// prose are often field accesses. The survey is partial, so an unindexed
// file (e.g. a macro header) is left to pinned evidence review.
pub(super) fn experiment_reference_error(
    survey: &Survey,
    definitions: &Definitions<'_>,
    article: &Article,
    field: &str,
    text: &str,
    lines: &mut ReferenceLines<'_>,
) -> Option<String> {
    if field == "question" || field == "title" {
        return return_variants::check(lines, survey, article, text);
    }
    if field == "coverage.condition"
        && definitions.get(article.source.symbol.as_str()).is_some_and(|defs| defs.len() == 1)
    {
        if let Some(reason) = requested_examples::condition_error(
            &survey.topic, &article.source.symbol, &article.title, text,
        ) {
            return Some(reason);
        }
    }
    // Generated recipes are owned by the engine, not editable prose.
    let contrast = field.starts_with("coverage.contrast.");
    if (!contrast && checkpoints::pinned_experiments(survey).any(|key| key == article.key))
        || survey.route.as_ref().is_some_and(|route| {
            (field == "coverage.condition" && route.shared_setup(article))
                || route.fixed_experiments(article)[usize::from(contrast)].is_some()
        })
    {
        return None;
    }
    if let Some(reason) = return_variants::check(lines, survey, article, text)
        .or_else(|| experiment_facts::check(lines, survey, definitions, article, field, text)) {
        return Some(reason);
    }
    if !EXPERIMENT_FILE.is_match(text) {
        return None;
    }
    if let Some(reason) = check_definition_claim(&article.source, text, || {
        indexed_definition(survey, &article.source)
    }) {
        return Some(reason);
    }
    let mut locations = Vec::new();
    for capture in EXPERIMENT_FILE.captures_iter(text) {
        let name = capture.get(1).or_else(|| capture.get(2))?.as_str().trim();
        let name = name.strip_prefix("./").unwrap_or(name);
        let matches = |path: &str| path == name
            || (!name.contains('/') && path.rsplit('/').next() == Some(name));
        let mut paths = survey.files.keys().map(String::as_str).chain(
            sources(article).map(|s| s.path.as_str())
        ).filter(|p| matches(p)).collect::<BTreeSet<_>>();
        let Some(path) = paths.pop_first() else { continue };
        if !paths.is_empty() {
            return Some(format!("引用的 {name} 对应多个源码文件，请写明仓库相对路径"));
        }
        if let Some(range) = capture.get(3) {
            if let Ok(line) = range.as_str().parse::<usize>() {
                locations.push((range.start(), path, line));
            }
            if let Some(error) = lines.check(
                survey, &article.source, path, range.as_str(), &text[range.end()..],
            ) {
                return Some(error);
            }
        }
        if sources(article).any(|s| s.path == path) {
            continue;
        }
        // A caller can establish the trigger. A callee must be reached
        // inside the cited window, not elsewhere in the enclosing function.
        let connected = sources(article).any(|source| {
            let Some(&[(owner, def)]) = definitions.get(source.symbol.as_str()).map(Vec::as_slice)
            else { return false };
            if owner != source.path {
                return false;
            }
            survey.files[path]["result"]["definitions"].as_array().into_iter().flatten().any(|d| {
                d["calls"].as_array().into_iter().flatten().any(|call| call[1] == source.symbol)
            }) || def["calls"].as_array().into_iter().flatten().any(|call| {
                call[0].as_u64().is_some_and(|line| (source.start..=source.end).contains(&(line as usize)))
                    && matches!(call[1].as_str().and_then(|name| definitions.get(name)).map(Vec::as_slice),
                        Some([(target, _)]) if *target == path)
            })
        });
        if !connected {
            return Some(format!("引用的 {path} 不在本篇引文或已索引的直接调用关系中，请依据 {} 的片段修订或补充引文", article.source.path));
        }
    }
    experiment_facts::located_returns(lines, survey, &article.source, text, &locations)
        .or_else(|| argument_paths::boolean::check(lines.cwd?, survey, &article.source, text, &locations))
}

fn call_sites<'a>(
    definitions: &Definitions<'a>,
    name: &str,
    callee: &str,
) -> Vec<(&'a str, usize)> {
    let mut sites = Vec::new();
    for (path, d) in definitions.get(name).into_iter().flatten() {
        for call in d["calls"].as_array().into_iter().flatten() {
            if call[1] == callee {
                if let Some(line) = call[0].as_u64() {
                    sites.push((*path, line as usize));
                }
            }
        }
    }
    sites
}

// A setup chapter can introduce a different operation (configuration, for
// example). It must form a connected reading path, be required by the next
// chapter and contain no evidence from the promised entry path. Derive this
// boundary again on review and replay, including edits to dependencies.
fn route_start(
    outline: &Outline,
    articles: &[&Article],
    groups: &[&Group],
    definitions: &Definitions<'_>,
) -> usize {
    let Some(setup) = outline.parts.first().and_then(|p| p.chapters.first()) else {
        return 0;
    };
    let n = setup.articles.len();
    let Some(entry) = articles.get(n) else {
        return 0;
    };
    if n == 0
        || !articles[..n]
            .iter()
            .map(|a| &a.key)
            .eq(setup.articles.iter().map(|a| &a.key))
    {
        return 0;
    }
    let mut prior = HashSet::new();
    for a in &articles[..=n] {
        if !prior.is_empty() && !a.after.iter().any(|key| prior.contains(key)) {
            return 0;
        }
        prior.insert(&a.key);
    }
    let mut found = false;
    for group in groups {
        let Some(caller) = &group.entry else { continue };
        if articles[..n].iter().flat_map(|a| sources(a)).any(|s| {
            group
                .edges
                .iter()
                .flatten()
                .any(|symbol| symbol == &s.symbol)
        }) {
            return 0;
        }
        for [name, callee] in &group.edges {
            if name != caller {
                continue;
            }
            let sites = call_sites(definitions, caller, callee);
            if sites.len() != 1 || !cites_call(entry, caller, &sites) {
                return 0;
            }
            found = true;
        }
    }
    if found { n } else { 0 }
}

// The outline is already structurally valid. Move complete units, preserving
// membership and every dependency. No experiment batch has been issued yet.
pub(super) fn order_plan_entry(
    cwd: &Path,
    survey: &Survey,
    outline: &mut Outline,
    stages: &BTreeMap<String, Vec<String>>,
) -> Result<(), crate::workflow::revision::Rejection> {
    use crate::workflow::revision::{Issue, Rejection};
    let Some(route) = &survey.route else {
        return Ok(());
    };
    let text = format!("{} {} {}", survey.topic, outline.title, outline.promise);
    let definitions = indexed_definitions(survey);
    let mut required = BTreeMap::new();
    for group in route.promised(&text) {
        for [caller, callee] in &group.edges {
            if group.entry.as_ref() != Some(caller)
                || route.unresolved.contains(&format!("{caller} -> {callee}"))
            {
                continue;
            }
            let sites = call_sites(&definitions, caller, callee);
            let [(path, line)] = sites.as_slice() else {
                continue;
            };
            if let Some(source) = verified_plan_call(cwd, survey, path, caller, callee, *line) {
                required.insert((caller, callee), source);
            }
        }
    }
    let covers = |a: &Article| {
        required
            .values()
            .all(|s| cites_call(a, &s.symbol, &[(&s.path, s.start)]))
    };
    let first = &outline.parts[0].chapters[0].articles[0];
    if covers(first) {
        return Ok(());
    }

    let mut owners = Vec::new();
    for (p, part) in outline.parts.iter().enumerate() {
        for (c, chapter) in part.chapters.iter().enumerate() {
            for (a, article) in chapter.articles.iter().enumerate() {
                if stages[&article.key].iter().any(|s| s == "entry") && covers(article) {
                    owners.push((p, c, a));
                }
            }
        }
    }
    if let &[(p, c, a)] = owners.as_slice() {
        let articles: Vec<_> = outline_articles(outline).collect();
        let start = route_start(outline, &articles, &route.promised(&text), &definitions);
        if start > 0
            && covers(articles[start])
            && stages[&articles[start].key].iter().any(|s| s == "entry")
        {
            return Ok(());
        }
        outline.parts[..=p].rotate_right(1);
        let chapters = &mut outline.parts[0].chapters;
        chapters[..=c].rotate_right(1);
        chapters[0].articles[..=a].rotate_right(1);

        let mut earlier = HashSet::new();
        let mut valid = true;
        for article in outline_articles(outline) {
            dependency_errors(article, &earlier, |_, _| valid = false);
            earlier.insert(&article.key);
        }
        if valid {
            return Ok(());
        }
        let chapters = &mut outline.parts[0].chapters;
        chapters[0].articles[..=a].rotate_left(1);
        chapters[..=c].rotate_left(1);
        outline.parts[..=p].rotate_left(1);
    }
    let first = &outline.parts[0].chapters[0].articles[0];
    let missing = required
        .iter()
        .filter(|(_, s)| !cites_call(first, &s.symbol, &[(&s.path, s.start)]))
        .map(|((caller, callee), s)| {
            format!("{caller} → {callee} ({}:{}–{})", s.path, s.start, s.end)
        })
        .collect::<Vec<_>>()
        .join("、");
    let message = format!("首篇 {} 缺少入口调用 {missing}，无法在保留阅读和写作依赖时唯一确定可前移的入口篇。请保留首篇 key 和依赖，修订首篇主题和引文。",first.key);
    // plan / part / chapter always precede the first article.
    let mut fields = vec!["source", "title", "question"];
    if !first.supporting_sources.is_empty() {
        fields.push("supporting_sources");
    }
    let issues = fields
        .into_iter()
        .map(|field| Issue {
            path: format!("/records/3/{field}"),
            code: "entry_call".into(),
            message: message.clone(),
        })
        .collect();
    Err(Rejection { issues, message })
}

// One reserved citation for a fixed comparison whose submitted evidence
// already fills all writer slots. The validator recomputes the exact call
// from the pinned tree, so this is not a general fourth writer slot.
pub(super) fn fixed_call_extension(cwd: &Path, survey: &Survey, article: &Article) -> Option<Source> {
    if article.supporting_sources.len() != MAX_SUPPORTING_SOURCES {
        return None;
    }
    let route = survey.route.as_ref()?;
    let mut groups = route.experiment_groups(article);
    groups.retain(|g| g.compare.as_ref() == Some(&article.source.symbol));
    let [group] = groups.as_slice() else {
        return None;
    };
    let caller = group.compare.as_ref()?;
    if !group.has_fixed_pair() || article.source.symbol != *caller {
        return None;
    }
    let defs = indexed_definitions(survey);
    let covered = group.cited_targets(article, &defs);
    if covered.is_empty() {
        return None;
    }
    // Several sibling calls may fit in one pinned excerpt. Bind the
    // smallest window covering *all* occurrences, never pick an arbitrary
    // occurrence when the same callee appears on both branch arms.
    let missing = group.edges.iter()
        .filter(|[name, to]| name == caller && !covered.contains(&(name.clone(), to.clone())))
        .map(|[_, to]| to.as_str());
    verified_call_window(cwd, survey, &defs, &article.source.path, caller, missing)
}

fn verified_call_window<'a>(
    cwd: &Path,
    survey: &Survey,
    defs: &Definitions<'_>,
    path: &str,
    caller: &str,
    targets: impl Iterator<Item = &'a str>,
) -> Option<Source> {
    let route = survey.route.as_ref()?;
    let raw = source_text(cwd, &survey.revision, path).ok()?;
    let tree = symbols::index(graph_language(path).ok()?, &raw).ok()?;
    let mut definitions = tree.iter().filter(|s| s.kind == Kind::Definition && s.name == *caller);
    let definition = definitions.next()?;
    if definitions.next().is_some() {
        return None;
    }
    let mut start = usize::MAX;
    let mut end = 0;
    for to in targets {
        let sites = call_sites(defs, caller, to);
        if sites.is_empty() || route.unresolved.contains(&format!("{caller} -> {to}")) {
            return None;
        }
        let mut lines = BTreeSet::new();
        for call in tree.iter().filter(|s| definition.contains_call(s) && s.name == to) {
            start = start.min(call.start);
            end = end.max(call.end);
            lines.insert((path, call.start));
        }
        if lines != sites.into_iter().collect() {
            return None;
        }
    }
    (end.checked_sub(start)? < MAX_EXCERPT).then(|| Source {
        path: path.into(), symbol: caller.into(), start, end, definition: None,
    })
}

// Ask about observable events, including a possible miss. A static edge
// proves a call site exists, not that either run will reach it.
fn observation_question(owner: &str, main: &str, control: &str) -> String {
    if main == control {
        format!("对照两组实验，沿 {owner} 的调用路径，{main} 的命中情况有何不同？")
    } else {
        format!("沿 {owner} 的调用路径，主实验能否观察到 {main}，对照实验能否观察到 {control}？")
    }
}

fn observation_sources(
    cwd: &Path,
    survey: &Survey,
    defs: &Definitions<'_>,
    article: &Article,
    edges: &[[String; 2]],
    targets: [&str; 2],
) -> Option<Vec<Source>> {
    let owner = article.source.symbol.as_str();
    let mut required = BTreeMap::<&str, BTreeSet<&str>>::new();
    for target in targets {
        let mut next = target;
        let mut visited = BTreeSet::new();
        while next != owner {
            if !visited.insert(next) || visited.len() > 12 {
                return None;
            }
            let mut parents = edges.iter().filter(|edge| edge[1] == next);
            let caller = parents.next()?[0].as_str();
            if parents.next().is_some() {
                return None;
            }
            required.entry(caller).or_default().insert(next);
            next = caller;
        }
    }
    let mut extra = Vec::new();
    for (caller, calls) in required {
        let [(path, _)] = defs.get(caller)?.as_slice() else { return None };
        let mut source = verified_call_window(cwd, survey, defs, path, caller, calls.into_iter())?;
        if sources(article).any(|s| s.covers_citation(&source)) {
            continue;
        }
        if article.supporting_sources.len() + extra.len() >= MAX_SUPPORTING_SOURCES {
            return None;
        }
        let span = indexed_definition(survey, &source)?;
        source.start = source.end.saturating_sub(MAX_EXCERPT - 1).max(span.start);
        extra.push(source);
    }
    Some(extra)
}

// A local re-windowing may drop an already validated comparison edge.
// Restore only prior witnesses from this same definition. Never evict
// submitted citations or relax the cap to accommodate a patch.
pub(super) fn retain_comparison_calls(
    survey: &Survey,
    old: &Article,
    primary: &Source,
    supporting: &mut Vec<Source>,
) {
    if primary.symbol != old.source.symbol
        || primary.path != old.source.path
        || supporting.len() >= MAX_SUPPORTING_SOURCES
    {
        return;
    }
    let Some(route) = &survey.route else { return };
    let defs = indexed_definitions(survey);
    let mut candidate = Article {
        source: primary.clone(),
        supporting_sources: supporting.clone(),
        ..old.clone()
    };
    let required = route.fixed_targets(old, &defs);
    if required.is_empty() {
        return;
    }
    for prior in sources(old).filter(|s| s.symbol == primary.symbol && s.path == primary.path) {
        if candidate.supporting_sources.len() >= MAX_SUPPORTING_SOURCES {
            break;
        }
        let missing = required.iter().any(|(caller, callee)| {
            let sites = call_sites(&defs, caller, callee);
            caller == &prior.symbol
                && !cites_call(&candidate, caller, &sites)
                && sites.iter().any(|(path, line)| {
                    *path == prior.path && (prior.start..=prior.end).contains(line)
                })
        });
        if missing {
            candidate.supporting_sources.push(prior.clone());
        }
    }
    *supporting = candidate.supporting_sources;
}

// If both arms observe the same call, the line-by-line explanation
// belongs on the evidence containing that event, not on the setup.
// Preserve every citation. Do not repurpose the reserved extension slot.
pub(super) fn focus_observed_call(
    cwd: &Path,
    survey: &Survey,
    article: &mut Article,
    coverage: &Coverage,
) -> bool {
    let Some(route) = &survey.route else {
        return false;
    };
    let Some(other) = coverage.contrast.as_ref() else {
        return false;
    };
    let (Some(a), Some(b)) = (&coverage.expected, &other.expected) else {
        return false;
    };
    if a.symbol != b.symbol
        || a.executed == b.executed
        || article.supporting_sources.is_empty()
        || article.supporting_sources.len() > MAX_SUPPORTING_SOURCES
    {
        return false;
    }
    let mut bound = article.clone();
    bound.coverage = Some(coverage.clone());
    if !route.fixed_experiments(&bound).iter().all(Option::is_some) {
        return false;
    }
    let primary = &article.source;
    let Some(window) = verified_call_window(
        cwd,
        survey,
        &indexed_definitions(survey),
        &primary.path,
        &primary.symbol,
        std::iter::once(a.symbol.as_str()),
    ) else {
        return false;
    };
    if primary.start <= window.end && window.start <= primary.end {
        return false;
    }
    let mut owners = article
        .supporting_sources
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            s.path == primary.path
                && s.symbol == primary.symbol
                && s.start <= window.start
                && window.end <= s.end
        });
    let Some((index, _)) = owners.next() else {
        return false;
    };
    if owners.next().is_some() {
        return false;
    }
    std::mem::swap(&mut article.source, &mut article.supporting_sources[index]);
    true
}

pub(super) fn verified_extension(cwd: &Path, survey: &Survey, article: &Article) -> bool {
    if article.supporting_sources.len() != MAX_SUPPORTING_SOURCES + 1
        || !article.coverage.as_ref().is_some_and(|c| c.stages.iter().any(|s| s == "branch"))
    {
        return false;
    }
    let mut base = article.clone();
    let Some(last) = base.supporting_sources.pop() else {
        return false;
    };
    fixed_call_extension(cwd, survey, &base).is_some_and(|s| s.citation() == last.citation())
}

pub(super) fn comparison_extensions(
    cwd: &Path,
    survey: &Survey,
    outline: &Outline,
    stages: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Source> {
    let mut result = BTreeMap::new();
    let Some(route) = &survey.route else {
        return result;
    };
    let text = format!("{} {} {}", survey.topic, outline.title, outline.promise);
    let defs = indexed_definitions(survey);
    for group in route
        .promised(&text)
        .into_iter()
        .filter(|g| g.has_fixed_pair())
    {
        let mut owners = outline_articles(outline).filter(|a| {
            stages[&a.key].iter().any(|s| s == "branch")
                && !group.cited_targets(a, &defs).is_empty()
        });
        let Some(owner) = owners.next() else { continue };
        if owners.next().is_some() {
            continue;
        }
        if group.compare.as_ref() != Some(&owner.source.symbol)
            || route.fixed_batch_pair(owner, &text).is_none() {
            continue;
        }
        if let Some(source) = fixed_call_extension(cwd, survey, owner) {
            result.insert(owner.key.clone(), source);
        }
    }
    result
}

// Allocate fixed comparisons only after the entry and source owners are stable.
// No label is moved to an unrelated article to make room.
pub(super) fn reserve_fixed_branches(
    cwd: &Path,
    survey: &Survey,
    outline: &Outline,
    stages: &mut BTreeMap<String, Vec<String>>,
) -> Result<(), String> {
    let Some(route) = &survey.route else {
        return Ok(());
    };
    let text = format!("{} {} {}", survey.topic, outline.title, outline.promise);
    let articles: Vec<_> = outline_articles(outline).collect();
    let definitions = indexed_definitions(survey);
    let mut required = BTreeSet::new();
    for group in route
        .promised(&text)
        .into_iter()
        .filter(|g| g.has_fixed_pair())
    {
        for [caller, callee] in &group.edges {
            if group.compare.as_ref() != Some(caller)
                || route.unresolved.contains(&format!("{caller} -> {callee}"))
            {
                continue;
            }
            let sites = call_sites(&definitions, caller, callee);
            let [(path, line)] = sites.as_slice() else {
                continue;
            };
            let mut owners = articles
                .iter()
                .enumerate()
                .filter(|(_, a)| cites_call(a, caller, &sites));
            let Some((index, article)) = owners.next() else {
                continue;
            };
            if owners.next().is_some()
                || stages[&article.key].iter().any(|s| s == "branch")
                || route.fixed_batch_pair(article, &text).is_none()
            {
                continue;
            }
            if verified_plan_call(cwd, survey, path, caller, callee, *line).is_some() {
                required.insert(index);
            }
        }
    }
    let start = route_start(outline, &articles, &route.promised(&text), &definitions);
    // Keep both the setup and the main route entry labels.
    // a state/result pair has a choice only if another owner keeps one.
    let mut ordered: Vec<_> = required.into_iter().collect();
    ordered.sort_by_key(|&i| {
        let labels = &stages[&articles[i].key];
        labels.len() == 2 && !labels.iter().any(|s| s == "entry")
    });
    let mut candidate = stages.clone();
    for i in ordered {
        let key = &articles[i].key;
        let labels = &candidate[key];
        let mut next = labels.clone();
        if labels.len() == 2 {
            let remove = labels.iter().position(|s| i != 0 && i != start && s == "entry")
                .or_else(|| labels.iter().position(|s| s != "entry"
                    && candidate.iter().any(|(other, values)| other != key && values.contains(s))))
                .ok_or_else(|| format!("文章 {key} 的固定对照必须包含 branch，保留首篇 entry 及全书唯一阶段后无空位，请调整目录中的阶段分配"))?;
            next.remove(remove);
        }
        next.push("branch".into());
        candidate.insert(key.clone(), next);
    }
    *stages = candidate;
    Ok(())
}

// A fixed experiment cannot be rewritten to fit a short citation. Resolve
// an explicitly requested call only when the index and pinned tree agree
// on a single caller already cited by this article.
fn experiment_excerpt(cwd: &Path, survey: &Survey, article: &Article, request: &str) -> Option<Source> {
    let coverage = article.coverage.as_ref()?;
    let fixed = survey.route.as_ref()?.fixed_experiments(article);
    let names: BTreeSet<_> = request.split(|c: char| !c.is_alphanumeric() && c != '_').collect();
    let definitions = indexed_definitions(survey);
    let mut calls = BTreeSet::new();
    for (expected, recipe) in [coverage.expected.as_ref(), coverage.contrast.as_ref()?.expected.as_ref()]
        .into_iter().zip(fixed)
    {
        let (Some(expected), Some(_)) = (expected, recipe) else { continue };
        let callee = expected.symbol.as_str();
        if !expected.executed || !names.contains(callee) { continue; }
        for source in std::iter::once(&article.source).chain(&article.supporting_sources) {
            let caller = source.symbol.as_str();
            if !call_sites(&definitions, caller, callee).is_empty() {
                calls.insert((source.path.as_str(), caller, callee));
            }
        }
    }
    // A comparison can name both expected outcomes. Prefer a uniquely
    // named caller/callee pair, never the first case or a substring match.
    if calls.len() > 1 {
        calls.retain(|(_, caller, _)| names.contains(caller));
    }
    if calls.len() != 1 { return None; }
    let &(path, caller, callee) = calls.first()?;
    let mut source = verified_call_window(cwd, survey, &definitions, path, caller, std::iter::once(callee))?;
    if std::iter::once(&article.source).chain(&article.supporting_sources).any(|s|
        s.path == path && s.symbol == caller && s.start <= source.start && source.end <= s.end)
    {
        return None;
    }
    let span = indexed_definition(survey, &source)?;
    let room = MAX_EXCERPT.checked_sub(source.end - source.start + 1)?;
    source.start = source.start.saturating_sub(room / 2).max(span.start);
    source.end = span.end.min(source.start.saturating_add(MAX_EXCERPT - 1));
    Some(source)
}

// A question can dispute a fixed prediction by naming an intermediate
// branch. Add evidence for that branch only, never infer execution from
// reachability. The ordinary review still decides whether the question holds.
fn experiment_branch_excerpt(
    cwd: &Path,
    survey: &Survey,
    article: &Article,
    request: &str,
) -> Option<Source> {
    let route = survey.route.as_ref()?;
    let c = article.coverage.as_ref()?;
    let expected = [c.expected.as_ref(), c.contrast.as_ref()?.expected.as_ref()];
    let named = |name: &str| crate::learn_cite::contains_word(request, name);
    let mut outcomes = expected.into_iter().zip(route.fixed_experiments(article))
        .filter_map(|(event, recipe)| {
            recipe?;
            event.filter(|e| e.executed && named(&e.symbol))
        });
    let outcome = outcomes.next()?;
    if outcomes.next().is_some() {
        return None;
    }
    let site = requested_call(survey, article, request)?;
    let defs = indexed_definitions(survey);
    let mut targets = BTreeSet::new();
    for group in route.experiment_groups(article) {
        for [caller, next] in &group.edges {
            if caller != &site.symbol || !named(next)
                || call_sites(&defs, caller, next) != [(site.path.as_str(), site.start)]
            {
                continue;
            }
            if next == &outcome.symbol || (group.edges.iter().any(|[a, b]| a == next && b == &outcome.symbol)
                && !route.unresolved.contains(&format!("{next} -> {}", outcome.symbol))
                && !call_sites(&defs, next, &outcome.symbol).is_empty())
            {
                targets.insert(next.as_str());
            }
        }
    }
    if targets.len() != 1 {
        return None;
    }
    let mut source = verified_call_window(cwd, survey, &defs, &site.path, &site.symbol, targets.into_iter())?;
    // A disputed branch depends on guards and early exits before the call.
    // Keep the entire call and spend the remaining window on that prefix.
    let span = indexed_definition(survey, &source)?;
    source.start = source.end.saturating_sub(MAX_EXCERPT - 1).max(span.start);
    Some(source)
}

impl OutlineReview {
    // Older checkpoints can predate stage allocation. Rebuild only the
    // missing fixed pairs and submit them through the ordinary patch gate.
    pub(crate) fn fixed_branch_repair(
        &self,
        cwd: &Path,
        draft: &str,
        raw: &str,
        inventory: &EvidenceInventory,
        evidence: Option<&str>,
    ) -> Option<String> {
        if self.gap_repair.is_none() {
            let [key] = self.articles.as_deref()? else { return None };
            let [issue] = self.issues.as_slice() else { return None };
            let survey: Survey = decode(raw).ok()?;
            let outline: Outline = decode(draft).ok()?;
            let article = outline_articles(&outline).find(|a| a.key == *key)?;
            if article.supporting_sources.len() >= MAX_SUPPORTING_SOURCES { return None; }
            if self.citation_repair.is_some() {
                return None;
            }
            let mut repair = self.clone();
            let extra = if issue.target == format!("articles.{key}.supporting_sources") {
                experiment_excerpt(cwd, &survey, article, &issue.requirement)
                    .or_else(|| experiment_branch_excerpt(cwd, &survey, article, &issue.requirement))
            } else if issue.target == format!("articles.{key}.question") {
                // Record the actual evidence delta and retain the reviewer's
                // requirement for explicit resolution on the next pass.
                repair.issues[0].target = format!("articles.{key}.supporting_sources");
                experiment_branch_excerpt(cwd, &survey, article, &issue.requirement)
            } else {
                None
            }?;
            let patch = json!({"articles":[{"key":key,"add_sources":[extra]}]}).to_string();
            return repair.apply(cwd, draft, raw, &patch, inventory, evidence).ok();
        }
        let gaps = self.gap_repair.as_ref()?;
        // A single missing definition with one authorized owner needs no
        // model rewrite. Verify the pinned edge and use the normal patch gate.
        if let (1, 1, Some(Gap::Definition(name))) =
            (gaps.issues.len(), gaps.source_edits.len(), gaps.issues.first())
        {
            let survey: Survey = decode(raw).ok()?;
            let outline: Outline = decode(draft).ok()?;
            let key = gaps.source_edits.first()?;
            let article = outline_articles(&outline).find(|a| a.key == *key)?;
            if article.supporting_sources.len() >= MAX_SUPPORTING_SOURCES {
                return None;
            }
            let extra = verified_callee(cwd, &survey, article, name, 1, None)?;
            if extra.path != article.source.path {
                return None;
            }
            let patch = json!({"articles":[{"key":key,"add_sources":[extra]}]}).to_string();
            return self.apply(cwd, draft, raw, &patch, inventory, evidence).ok();
        }
        if gaps.issues.is_empty() || !gaps.issues.iter().all(|g| matches!(g, Gap::Contrast(..) | Gap::Call(..))) {
            return None;
        }
        let survey: Survey = decode(raw).ok()?;
        let route = survey.route.as_ref()?;
        let outline: Outline = decode(draft).ok()?;
        let mut stages = outline_articles(&outline)
            .map(|a| Some((a.key.clone(), a.coverage.as_ref()?.stages.clone())))
            .collect::<Option<BTreeMap<_, _>>>()?;
        reserve_fixed_branches(cwd, &survey, &outline, &mut stages).ok()?;
        let extensions = comparison_extensions(cwd, &survey, &outline, &stages);
        let text = format!("{} {} {}", survey.topic, outline.title, outline.promise);
        let mut edits = Vec::new();
        for article in outline_articles(&outline) {
            let original = article.coverage.as_ref()?;
            let mut edit = json!({"key":article.key});
            let extension = extensions.get(&article.key).filter(|_| !gaps.coverage_only(&article.key));
            if let Some(source) = extension {
                edit["add_sources"] = json!([source]);
            }
            let missing_pair = original.case_id.is_none() && original.expected.is_none()
                && original.contrast.as_ref().is_none_or(|c| c.case_id.is_none() && c.expected.is_none());
            if original.stages != stages[&article.key] || (extension.is_some() && missing_pair) {
                if !missing_pair { return None; }
                let mut coverage = route.fixed_batch_pair(article, &text)?;
                coverage["stages"] = json!(stages[&article.key]);
                edit["coverage"] = coverage;
            } else if extension.is_none() {
                continue;
            }
            edits.push(edit);
        }
        if edits.is_empty() {
            edits = gaps.citation_edits(cwd, &survey, &outline);
        }
        if edits.is_empty() {
            return None;
        }
        let patch = json!({"articles":edits}).to_string();
        self.apply(cwd, draft, raw, &patch, inventory, evidence)
            .ok()
    }
}

pub(super) fn next_wave(survey: &Survey, completed: usize) -> Option<usize> {
    let route = survey.route.as_ref()?;
    let len = operation::active(survey).len();
    // Older surveys carry only the first boundary.
    std::iter::once(route.followup_start?)
        .chain(route.later_starts.iter().copied())
        .filter(|&start| completed < start && start < len)
        .min()
}

pub(super) fn volume_number(survey: &Survey) -> Option<usize> {
    survey.route.as_ref()?.volume.as_ref().map(|v| v.number)
}

pub(super) fn fixed_operation(survey: &Survey) -> bool {
    !operation::active(survey).is_empty()
}

// Bind only graph-proven calls before rendering any experiment prompt. Work
// from the submitted citations so an inferred edge cannot create a
// new owner for the next edge. Never evict a writer's evidence or stage.
pub(super) fn allocate_plan_calls(
    cwd: &Path,
    survey: &Survey,
    outline: &mut Outline,
    stages: &mut BTreeMap<String, Vec<String>>,
) {
    if !operation::active(survey).is_empty() { return; }
    let Some(route) = &survey.route else { return };
    let text = format!("{} {} {}", survey.topic, outline.title, outline.promise);
    let groups = route.promised(&text);
    let definitions = indexed_definitions(survey);
    let mut articles: Vec<_> = outline
        .parts
        .iter_mut()
        .flat_map(|p| &mut p.chapters)
        .flat_map(|c| &mut c.articles)
        .collect();
    let inventory = EvidenceInventory::default();
    let mut edges = Vec::new();
    let mut handoffs = Vec::new();
    if route.groups.is_empty() {
        // With no project profile, join an explicit reading dependency only
        // when the parent calls this article's primary function directly.
        for (owner, article) in articles.iter().enumerate() {
            for key in &article.after {
                let Some(parent) = articles.iter().find(|a| a.key == *key) else {
                    continue;
                };
                let caller = &parent.source;
                let callee = &article.source;
                let unique = |s: &Source| {
                    matches!(definitions.get(s.symbol.as_str()).map(Vec::as_slice),
                    Some([(path,_)]) if *path == s.path)
                };
                if caller.symbol == callee.symbol || !unique(caller) || !unique(callee) {
                    continue;
                }
                let sites = call_sites(&definitions, &caller.symbol, &callee.symbol);
                if let [(_, line)] = sites.as_slice() {
                    if survey.prior_outline.is_none() && survey.migration.is_none()
                        && article.write_after.is_some()
                        && !article.writing_dependencies().contains(key)
                    {
                        handoffs.push((owner, key.clone(), caller.clone(), callee.symbol.clone(), *line));
                    }
                    if !cites_call(article, &caller.symbol, &sites)
                        && !cites_call(parent, &caller.symbol, &sites)
                    {
                        edges.push((
                            false,
                            false,
                            owner,
                            caller.symbol.clone(),
                            callee.symbol.clone(),
                            caller.path.clone(),
                            *line,
                        ));
                    }
                }
            }
        }
    }
    for group in groups {
        for [caller, callee] in &group.edges {
            let entry = group.entry.as_ref() == Some(caller);
            let comparison = group.compare.as_ref() == Some(caller);
            if comparison && !group.has_fixed_pair()
                || route.unresolved.contains(&format!("{caller} -> {callee}"))
            {
                continue;
            }
            let sites = call_sites(&definitions, caller, callee);
            if articles
                .iter()
                .take(if entry { 1 } else { articles.len() })
                .any(|a| {
                    cites_call(a, caller, &sites)
                        && (!comparison || stages[&a.key].iter().any(|s| s == "branch"))
                })
            {
                continue;
            }
            let Some([(path, def)]) = definitions.get(caller.as_str()).map(Vec::as_slice) else {
                continue;
            };
            let [(_, line)] = sites.as_slice() else {
                continue;
            };
            if !matches!((def["start"].as_u64(),def["end"].as_u64()),(Some(lo),Some(hi)) if (lo..=hi).contains(&(*line as u64)))
            {
                continue;
            }
            let callee_path = match definitions.get(callee.as_str()).map(Vec::as_slice) {
                Some([(file, _)]) => Some(*file),
                None => None, // A caller can prove a call without the callee body.
                _ => continue,
            };
            let mut candidates = Vec::new();
            // The first article may teach setup. Resolve an entry's
            // evidence before testing whether its owner can move forward.
            for (i, article) in articles.iter().enumerate() {
                if entry && !stages[&article.key].iter().any(|label| label == "entry") {
                    continue;
                }
                let primary = &article.source;
                // Use only submitted evidence. An explicitly named edge with
                // a verified predecessor can disambiguate several chapters
                // about the callee. A single mention is weaker than a primary.
                let names = tokens(&article.question);
                let named_caller = names.contains(caller.as_str());
                let named_callee = names.contains(callee.as_str());
                let from_parent = !entry
                    && !comparison
                    && (named_caller || named_callee)
                    && group.edges.iter().any(|[parent, target]| {
                        if target != caller
                            || route.unresolved.contains(&format!("{parent} -> {caller}"))
                        {
                            return false;
                        }
                        let prior = call_sites(&definitions, parent, caller);
                        let [(file, at)] = prior.as_slice() else {
                            return false;
                        };
                        let explicit = named_caller
                            && named_callee
                            && primary.symbol == *parent
                            && primary.path == *file;
                        (explicit || cites_call(article, parent, &prior))
                            && verified_plan_call(cwd, survey, file, parent, caller, *at).is_some()
                    });
                // A submitted call into the primary function can anchor the
                // preceding named hop, or the other arm of a fixed pair.
                let cites_primary = |parent: &str| {
                    let child = &primary.symbol;
                    if route.unresolved.contains(&format!("{parent} -> {child}"))
                        || !group.edges.iter().any(|[a, b]| a == parent && b == child)
                        || !matches!(definitions.get(child.as_str()).map(Vec::as_slice),
                            Some([(file, _)]) if *file == primary.path)
                    {
                        return false;
                    }
                    let sites = call_sites(&definitions, parent, child);
                    matches!(sites.as_slice(), [(file, at)] if cites_call(article, parent, &sites)
                        && verified_plan_call(cwd, survey, file, parent, child, *at).is_some())
                };
                let rank = if primary.symbol == *caller && primary.path == *path {
                    0
                } else if from_parent && named_caller && named_callee {
                    1
                } else if primary.symbol == *callee && Some(primary.path.as_str()) == callee_path {
                    2
                } else if entry
                    && stages[&article.key].iter().any(|label| label == "entry")
                    && article
                        .supporting_sources
                        .iter()
                        .any(|s| s.symbol == *callee && Some(s.path.as_str()) == callee_path)
                    && {
                        let title = tokens(&article.title);
                        (named_caller || title.contains(caller.as_str()))
                            && (named_callee || title.contains(callee.as_str()))
                    }
                {
                    // The declared entry explicitly names the edge and cites
                    // its target. Bind the pinned call even if another excerpt
                    // was submitted first. Never remove the writer's sources.
                    2
                } else if from_parent {
                    3
                } else if comparison
                    && stages[&article.key].iter().any(|label| label == "branch")
                    && group
                        .edges
                        .iter()
                        .any(|[parent, sibling]| parent == caller && sibling == &primary.symbol)
                    && article
                        .supporting_sources
                        .iter()
                        .any(|s| s.symbol == *callee && Some(s.path.as_str()) == callee_path)
                {
                    // This branch already quotes both sibling targets.
                    4
                } else if !entry
                    && !comparison
                    && named_caller
                    && named_callee
                    && cites_primary(callee)
                {
                    5
                } else if comparison
                    && !entry
                    && stages[&article.key].iter().any(|label| label == "branch")
                    && group.edges.iter().filter(|[a, _]| a == caller).count() == 2
                    && cites_primary(caller)
                {
                    6
                } else {
                    continue;
                };
                candidates.push(((entry && i != 0, rank), i));
            }
            candidates.sort_unstable();
            let Some(&(rank, owner)) = candidates.first() else {
                continue;
            };
            if candidates.get(1).is_some_and(|(r, _)| *r == rank) {
                continue;
            }
            edges.push((
                entry,
                comparison,
                owner,
                caller.clone(),
                callee.clone(),
                (*path).to_owned(),
                *line,
            ));
        }
    }
    // Reserve scarce evidence slots for the entry and fixed comparisons first.
    edges.sort_by_key(|e| (!e.0, !e.1));
    let original_counts: Vec<_> = articles
        .iter()
        .map(|a| a.supporting_sources.len())
        .collect();
    for (_, comparison, owner, caller, callee, path, line) in edges {
        let article = &mut articles[owner];
        let Some(labels) = stages.get_mut(&article.key) else {
            continue;
        };
        let branch = labels.iter().any(|s| s == "branch");
        let covered = cites_call(article, &caller, &[(&path, line)]);
        let Some(mut source) = verified_plan_call(cwd, survey, &path, &caller, &callee, line)
        else {
            continue;
        };
        let mut candidate = (*article).clone();
        if !covered {
            if candidate.supporting_sources.len() >= MAX_SUPPORTING_SOURCES {
                // Only join engine-added calls in the same pinned function.
                // Keep submitted excerpts byte-for-byte, even at capacity.
                let Some((index, prior)) = candidate
                    .supporting_sources
                    .iter()
                    .enumerate()
                    .skip(original_counts[owner])
                    .find(|(_, s)| {
                        comparison
                            && s.path == path
                            && s.symbol == caller
                            && s.end.max(source.end) - s.start.min(source.start) < MAX_EXCERPT
                    })
                else {
                    continue;
                };
                source.start = source.start.min(prior.start);
                source.end = source.end.max(prior.end);
                candidate.supporting_sources.remove(index);
            }
            if sources(article)
                .any(|s| s.path == path && s.start == source.start && s.end == source.end)
                || checked_article_source(cwd, survey, &inventory, &article.key, &mut source)
                    .is_err()
            {
                continue;
            }
            candidate.supporting_sources.push(source);
        }
        if comparison {
            if (!branch && labels.len() >= 2) || route.fixed_batch_pair(&candidate, &text).is_none() {
                continue;
            }
            if !branch {
                labels.push("branch".into());
            }
        }
        **article = candidate;
    }
    // Reading order alone does not serialize writers. Only a pinned,
    // unambiguous handoff visible in either article earns a dependency.
    for (owner, key, caller, callee, line) in handoffs {
        let Some(parent) = articles.iter().take(owner).find(|a| a.key == key) else { continue };
        let sites = [(caller.path.as_str(), line)];
        if (cites_call(parent, &caller.symbol, &sites)
            || cites_call(articles[owner], &caller.symbol, &sites))
            && verified_plan_call(cwd, survey, &caller.path, &caller.symbol, &callee, line).is_some()
        {
            if let Some(deps) = &mut articles[owner].write_after {
                if !deps.contains(&key) { deps.push(key); }
            }
        }
    }
}

// Survey call lists are bounded. Confirm uniqueness and the complete expression
// against the pinned syntax tree, including calls omitted by the survey.
fn verified_plan_call(
    cwd: &Path,
    survey: &Survey,
    path: &str,
    caller: &str,
    callee: &str,
    line: usize,
) -> Option<Source> {
    let raw = source_text(cwd, &survey.revision, path).ok()?;
    let sites = symbols::index(graph_language(path).ok()?, &raw).ok()?;
    let mut defs = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition && s.name == caller);
    let def = defs.next()?;
    if defs.next().is_some() {
        return None;
    }
    let mut calls = sites
        .iter()
        .filter(|s| def.contains_call(s) && s.name == callee);
    let call = calls.next()?;
    if calls.next().is_some() || call.start != line || call.end - call.start >= MAX_EXCERPT {
        return None;
    }
    Some(Source {
        path: path.into(),
        symbol: caller.into(),
        start: line,
        end: call.end,
        definition: None,
    })
}

// Keep a fixed comparison on its unique branch article. It must already
// cover one target. Never promote another article merely because it quotes
// the same caller, or guess between several candidate call sites.
fn share_experiment_sources(
    outline: &mut Outline,
    group: &Group,
    definitions: &Definitions<'_>,
    route: &Route,
) {
    let Some(caller) = group.compare.as_ref() else {
        return;
    };
    if !group.has_fixed_pair()
        || !matches!(
            definitions.get(caller.as_str()).map(Vec::as_slice),
            Some([_])
        )
    {
        return;
    }
    let mut articles: Vec<_> = outline
        .parts
        .iter_mut()
        .flat_map(|p| &mut p.chapters)
        .flat_map(|c| &mut c.articles)
        .collect();
    let mut owners = articles.iter().enumerate().filter(|(_, a)| {
        group.check_contrast(a).is_ok() && !group.cited_targets(a, definitions).is_empty()
    });
    let Some((owner, _)) = owners.next() else {
        return;
    };
    if owners.next().is_some() {
        return;
    }
    for [name, callee] in &group.edges {
        if name != caller
            || articles[owner].supporting_sources.len() >= MAX_SUPPORTING_SOURCES
            || route.unresolved.contains(&format!("{caller} -> {callee}"))
        {
            continue;
        }
        let sites = call_sites(definitions, caller, callee);
        let [(path, line)] = sites.as_slice() else {
            continue;
        };
        if cites_call(articles[owner], caller, &sites) {
            continue;
        }
        let source = articles
            .iter()
            .filter(|a| {
                a.coverage
                    .as_ref()
                    .is_some_and(|c| !c.stages.iter().any(|stage| stage == "branch"))
            })
            .flat_map(|a| sources(a))
            .find(|s| s.symbol == *caller && s.path == *path && s.start <= *line && *line <= s.end)
            .cloned()
            .or_else(|| {
                let owner = &articles[owner];
                let named = tokens(&owner.question).contains(callee.as_str())
                    || sources(owner).any(|s| s.symbol == *callee);
                if !named
                    || !matches!(
                        definitions.get(callee.as_str()).map(Vec::as_slice),
                        Some([_])
                    )
                {
                    return None;
                }
                let def = definitions.get(caller.as_str())?.first()?.1;
                let start = def["start"].as_u64()? as usize;
                let end = def["end"].as_u64()? as usize;
                (start..=end).contains(line).then(|| Source {
                    path: (*path).to_owned(),
                    symbol: caller.clone(),
                    start: *line,
                    end: *line,
                    definition: None,
                })
            });
        if let Some(source) = source {
            articles[owner].supporting_sources.push(source);
        }
    }
}

// A fresh draft may cite the callee implementation while asking about the
// caller. Supply the missing call site only for an unambiguous ordinary edge.
// Entry and experiment ownership still require an explicit choice by the writer.
pub(super) fn attach_named_calls(outline: &mut Outline, survey: &Survey) {
    let Some(route) = &survey.route else { return };
    let text = format!("{} {} {}", survey.topic, outline.title, outline.promise);
    let definitions = indexed_definitions(survey);
    let promised = route.promised(&text);
    for group in &promised {
        share_experiment_sources(outline, group, &definitions, route);
        for [caller, callee] in &group.edges {
            if group.entry.as_ref() == Some(caller) || group.compare.as_ref() == Some(caller)
                || route.unresolved.contains(&format!("{caller} -> {callee}"))
            {
                continue;
            }
            let sites = call_sites(&definitions, caller, callee);
            let [(path, line)] = sites.as_slice() else { continue };
            if !matches!(definitions.get(caller.as_str()).map(Vec::as_slice), Some([_]))
                || !matches!(definitions.get(callee.as_str()).map(Vec::as_slice), Some([_]))
                || outline_articles(outline).any(|a| cites_call(a, caller, &sites))
            {
                continue;
            }
            // The caller can already be covered in another article. For a
            // unique pinned route edge, attach its call site to the article
            // explaining the callee instead of overfilling the caller's slots.
            let linked = outline_articles(outline).any(|a| {
                sources(a).any(|s| s.symbol == *caller && s.path == *path)
            }) && promised.iter().flat_map(|g| &g.edges)
                .filter(|[_, target]| target == callee)
                .all(|[from, _]| from == caller);
            let mut owners = outline.parts.iter_mut().flat_map(|p| &mut p.chapters)
                .flat_map(|c| &mut c.articles).filter(|a| {
                    let words = tokens(&a.question);
                    a.source.symbol == *callee && words.contains(callee.as_str())
                        && (words.contains(caller.as_str()) || linked)
                });
            let Some(owner) = owners.next() else { continue };
            if owners.next().is_some() || owner.supporting_sources.len() >= MAX_SUPPORTING_SOURCES
                || sources(owner).any(|s| s.symbol == *caller)
            {
                continue;
            }
            owner.supporting_sources.push(Source {
                path: (*path).to_owned(),
                symbol: caller.clone(),
                start: *line,
                end: *line,
                definition: None,
            });
        }
    }
}

fn address_arguments<'a>(call: &symbols::Site, raw: &'a str) -> impl Iterator<Item = &'a str> {
    call.call_expression(raw)
        .and_then(|expr| expr.strip_prefix(&call.name))
        .and_then(|s| s.trim().strip_prefix('('))
        .and_then(|s| s.strip_suffix(')'))
        .filter(|args| args.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || ch.is_whitespace() || matches!(ch, '_' | ',' | '&')
        }))
        .into_iter()
        .flat_map(|args| args.split(','))
        .filter_map(|arg| arg.trim().strip_prefix('&').map(str::trim))
        .filter(|name| identifier(name))
}

// A function address passed to a call is evidence of a candidate
// definition, never proof that the callback ran. Only accept simple C
// argument lists and a single named, same-file, indexed definition.
pub(super) fn requested_callback(
    cwd: &Path,
    survey: &Survey,
    article: &Article,
    requirement: &str,
) -> Option<Source> {
    let s = &article.source;
    if graph_language(&s.path).ok()? != "c" {
        return None;
    }
    let raw = source_text(cwd, &survey.revision, &s.path).ok()?;
    let tree = symbols::index("c", &raw).ok()?;
    let owner = defining_site(&tree, s)?;
    let mut names = BTreeSet::new();
    for call in tree
        .iter()
        .filter(|c| owner.contains_call(c) && c.start >= s.start && c.end <= s.end)
    {
        names.extend(address_arguments(call, &raw)
            .filter(|name| crate::learn_cite::contains_word(requirement, name)));
    }
    if names.len() != 1 {
        return None;
    }
    let name = names.into_iter().next()?;
    if sources(article).any(|s| s.symbol == name) {
        return None;
    }
    let mut sites = tree
        .iter()
        .filter(|v| v.kind == Kind::Definition && v.name == name);
    let site = sites.next()?;
    if sites.next().is_some() {
        return None;
    }
    let candidate = Source {
        path: s.path.clone(),
        symbol: name.into(),
        start: site.start,
        end: site.end.min(site.start + MAX_EXCERPT - 1),
        definition: None,
    };
    indexed_definition(survey, &candidate)?;
    Some(candidate)
}

// A requested callee may be named correctly but anchored to unrelated
// lines. Only recover a whole, bounded definition reached by a cited call.
pub(super) fn requested_definition(
    cwd: &Path,
    survey: &Survey,
    article: &Article,
    source: &Source,
    slots: usize,
) -> Option<Source> {
    if slots == 0 || validate_citation_range(source).is_err()
        || indexed_definition(survey, source).is_some()
    {
        return None;
    }
    let fixed = verified_callee(cwd, survey, article, &source.symbol, slots, None)?;
    (fixed.path == source.path && (fixed.start > source.end || fixed.end < source.start))
        .then_some(fixed)
}

pub(super) fn missing_callee(
    cwd: &Path,
    survey: &Survey,
    article: &Article,
    request: &str,
) -> Option<Source> {
    let slots = MAX_SUPPORTING_SOURCES.checked_sub(article.supporting_sources.len())?;
    if slots == 0 { return None; }
    let definitions = indexed_definitions(survey);
    let names = request.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|name| !name.is_empty() && definitions.contains_key(name)
            && !sources(article).any(|s| s.symbol == *name))
        .collect::<BTreeSet<_>>();
    let mut matches = names.into_iter().filter_map(|name| {
        verified_callee(cwd, survey, article, name, slots, Some(request))
    });
    let only = matches.next()?;
    matches.next().is_none().then_some(only)
}

fn verified_callee(
    cwd: &Path,
    survey: &Survey,
    article: &Article,
    name: &str,
    slots: usize,
    request: Option<&str>,
) -> Option<Source> {
    let definitions = indexed_definitions(survey);
    let [(path, definition)] = definitions.get(name)?.as_slice() else { return None };
    let start = usize::try_from(definition["start"].as_u64()?).ok()?;
    let end = usize::try_from(definition["end"].as_u64()?).ok()?;
    if end.checked_sub(start)? >= slots * MAX_EXCERPT {
        return None;
    }
    let raw = source_text(cwd, &survey.revision, path).ok()?;
    let sites = symbols::index(graph_language(path).ok()?, &raw).ok()?;
    let mut matching = sites.iter().filter(|s| s.kind == Kind::Definition && s.name == name);
    let site = matching.next()?;
    if matching.next().is_some() || (site.start, site.end) != (start, end) {
        return None;
    }
    sources(article).any(|s| {
        let calls = call_sites(&definitions, &s.symbol, name);
        if request.is_some_and(|text| !matches!(calls.as_slice(), [(_, line)]
            if crate::learn_cite::contains_word(text, &line.to_string()))) {
            return false;
        }
        verified_call_window(cwd, survey, &definitions, &s.path, &s.symbol,
            std::iter::once(name)).is_some_and(|call| s.covers_citation(&call))
    }).then(|| Source {
        path: (*path).to_owned(), symbol: name.to_owned(), start, end, definition: None,
    })
}

// A full definition cannot be expanded to include its caller. Reuse an
// earlier citation only when the finding identifies the exact pinned edge.
pub(super) fn requested_incoming_call(
    cwd: &Path,
    survey: &Survey,
    outline: &Outline,
    article: &Article,
    request: &str,
) -> Option<Source> {
    let route = survey.route.as_ref()?;
    let primary = &article.source;
    let span = indexed_definition(survey, primary)?;
    if (span.start, span.end) != (primary.start, primary.end)
        || !crate::learn_cite::contains_word(request, &primary.symbol)
    {
        return None;
    }
    let definitions = indexed_definitions(survey);
    let mut found = None;
    for [caller, callee] in route.groups.iter().flat_map(|group| &group.edges) {
        if callee != &primary.symbol || !crate::learn_cite::contains_word(request, caller)
            || route.unresolved.contains(&format!("{caller} -> {callee}"))
            || ![caller, callee].iter().all(|name| {
                matches!(definitions.get(name.as_str()).map(Vec::as_slice), Some([_]))
            })
        {
            continue;
        }
        let sites = call_sites(&definitions, caller, callee);
        let [(path, line)] = sites.as_slice() else { continue };
        if !crate::learn_cite::contains_word(request, &line.to_string())
            || cites_call(article, caller, &sites)
        {
            continue;
        }
        let call = verified_call_window(cwd, survey, &definitions, path, caller, std::iter::once(callee.as_str()))?;
        for source in outline_articles(outline).take_while(|a| a.key != article.key).flat_map(sources) {
            if source.covers_citation(&call) {
                if found.is_some_and(|s: &Source| s.citation() != source.citation()) {
                    return None;
                }
                found = Some(source);
            }
        }
    }
    found.cloned()
}


// A reviewer may cite an external call as callee@path:line. Bind it
// only if the graph and the pinned syntax tree independently agree.
pub(super) fn external_call(
    cwd: &Path,
    survey: &Survey,
    article: &Article,
    request: &str,
) -> Option<Source> {
    static SITE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"([a-zA-Z_]\w*)@([a-zA-Z0-9_./-]+):([0-9]+)").unwrap()
    });
    let mut sites = SITE.captures_iter(request);
    let site = sites.next()?;
    let (callee, path, line) = (&site[1], &site[2], site[3].parse::<usize>().ok()?);
    if sites.next().is_some() || path == article.source.path {
        return None;
    }
    let defs = indexed_definitions(survey);
    let mut callers = defs.keys().copied().filter(|caller| {
        crate::learn_cite::contains_word(request, caller)
            && call_sites(&defs, caller, callee).contains(&(path, line))
    });
    let caller = callers.next()?;
    if callers.next().is_some() {
        return None;
    }
    let call = verified_call_window(cwd, survey, &defs, path, caller, std::iter::once(callee))?;
    ((call.start..=call.end).contains(&line) && !sources(article).any(|s| s.covers_citation(&call)))
        .then_some(call)
}

// A reviewer may request the next call after the one already shown.
// Derive only a unique named one-hop edge from the pinned graph. Do not
// guess a file or change the article's primary evidence or reading order.
pub(super) fn requested_call(
    survey: &Survey,
    article: &Article,
    requirement: &str,
) -> Option<Source> {
    let route = survey.route.as_ref()?;
    let defs = indexed_definitions(survey);
    let mut found = None;
    for [caller, callee] in route.groups.iter().flat_map(|group| &group.edges) {
        if ![caller, callee].iter().all(|name| {
            crate::learn_cite::contains_word(requirement, name)
                && matches!(defs.get(name.as_str()).map(Vec::as_slice), Some([_]))
        }) || route.unresolved.contains(&format!("{caller} -> {callee}"))
            || !sources(article)
                .any(|s| cites_call(article, &s.symbol, &call_sites(&defs, &s.symbol, caller)))
        {
            continue;
        }
        let sites = call_sites(&defs, caller, callee);
        let [(path, line)] = sites.as_slice() else {
            continue;
        };
        if cites_call(article, caller, &sites) {
            continue;
        }
        let candidate = Source {
            path: (*path).to_owned(),
            symbol: caller.clone(),
            start: *line,
            end: *line,
            definition: None,
        };
        if found
            .as_ref()
            .is_some_and(|s: &Source| s.citation() != candidate.citation())
        {
            return None;
        }
        found = Some(candidate);
    }
    found
}

fn cites_call(article: &Article, caller: &str, sites: &[(&str, usize)]) -> bool {
    sources(article).any(|s| {
        s.symbol == caller
            && sites
                .iter()
                .any(|&(path, line)| s.path == path && (s.start..=s.end).contains(&line))
    })
}

// Keep the minimal, graph-required entry label out of editorial
// revisions. Extra labels and unverified entry claims remain editable.
pub(super) fn pinned_entry<'a>(survey: &Survey, outline: &'a Outline) -> Option<&'a str> {
    let route = survey.route.as_ref()?;
    let text = format!("{} {} {}", survey.topic, outline.title, outline.promise);
    let groups = route.promised(&text);
    let definitions = indexed_definitions(survey);
    let articles: Vec<_> = outline_articles(outline).collect();
    let article = articles.get(route_start(outline, &articles, &groups, &definitions))?;
    if article.coverage.as_ref()?.stages != ["entry"] {
        return None;
    }
    groups
        .iter()
        .any(|group| {
            group.edges.iter().any(|[name, callee]| {
                group.entry.as_ref() == Some(name)
                    && cites_call(article, name, &call_sites(&definitions, name, callee))
            })
        })
        .then_some(article.key.as_str())
}

fn gaps_for(survey: &Survey, outline: &Outline, articles: Vec<&Article>) -> Result<Gaps, String> {
    let mut report = Gaps::default();
    let Some(route) = &survey.route else {
        return Ok(report);
    };
    let text = format!("{} {} {}", survey.topic, outline.title, outline.promise);
    let words = tokens(&text);

    for a in &articles {
        if a.coverage
            .as_ref()
            .is_some_and(|c| c.stages.iter().any(|s| s == "branch") && c.contrast.is_none())
        {
            report.issues.insert(Gap::Experiment(a.key.clone()));
            report.edits.insert(a.key.clone());
            report.messages.push(format!(
                "{} 缺少 branch 的 contrast 对照条件与观察结果",
                a.key
            ));
        }
    }
    let definitions = indexed_definitions(survey);
    for (name, defs) in &definitions {
        if !words.contains(name) {
            continue;
        }
        let mut candidates = Vec::new();
        let cited = defs.iter().any(|(path, d)| {
            let (Some(start), Some(end)) = (d["start"].as_u64(), d["end"].as_u64()) else {
                return false;
            };
            if candidates.len() < 3 {
                candidates.push(format!("{path}:{start}-{end}"));
            }
            articles.iter().copied().flat_map(sources).any(|s| {
                s.path == *path
                    && s.symbol == **name
                    && s.start >= start as usize
                    && s.end <= end as usize
            })
        });
        if !cited {
            report.issues.insert(Gap::Definition((*name).to_owned()));
            report.missing.insert((*name).to_owned());
            for article in &articles {
                if tokens(&article.title).contains(name)
                    || tokens(&article.question).contains(name)
                    || sources(article).any(|s| s.symbol == **name)
                {
                    report.allow_source_edit(article);
                }
            }
            report.messages.push(format!(
                "全书承诺的 {name} 缺引文，候选定义 {}",
                candidates.join("、")
            ));
        }
    }
    let groups = route.promised(&text);
    let start = route_start(outline, &articles, &groups, &definitions);
    for group in groups {
        let mut reported_contrast = false;
        let mut reported_fields = BTreeSet::new();
        for [name, callee] in &group.edges {
            let sites = call_sites(&definitions, name, callee);
            let Some(&(path, line)) = sites.first() else {
                return Err(format!(
                    "固定版本未确认 {name} → {callee}，请收窄承诺或重新限定调查范围"
                ));
            };
            let first = group.entry.as_ref() == Some(name);
            let compare = group.compare.as_ref() == Some(name);
            let mut cited = Vec::new();
            let mut errors = Vec::new();
            let candidates = if first { &articles[start..articles.len().min(start + 1)] } else { &articles };
            let accepted = candidates
                .iter()
                .any(|a| {
                    if !cites_call(a, name, &sites) {
                        return false;
                    }
                    cited.push(a.key.clone());
                    if compare {
                        if let Err(issue) = group.check_contrast(a) {
                            if let Some(issue) = issue {
                                errors.push(issue);
                            }
                            return false;
                        }
                    }
                    true
                });
            // Once the first article owns the pinned entry call, inserting
            // another article ahead of it would reopen that call gap.
            if let Some(article) = candidates.first().filter(|article| {
                first
                    && accepted
                    && article
                        .coverage
                        .as_ref()
                        .is_some_and(|c| !c.stages.iter().any(|s| s == "entry"))
            }) {
                if !report.issues.insert(Gap::EntryStage) {
                    continue;
                }
                report.edits.insert(article.key.clone());
                report.messages.push(format!(
                    "主流程第一篇 {} 已引用 {name} 的入口调用点，需在 coverage.stages 中包含 entry",
                    article.key
                ));
            }
            if !accepted {
                if !cited.is_empty() {
                    report
                        .issues
                        .insert(Gap::Contrast(name.clone(), callee.clone()));
                    // A coverage-only patch would duplicate the fixed experiment
                    // if this article also cites a branch another page already owns.
                    if group.has_fixed_pair() {
                        let covered: BTreeSet<_> = articles
                            .iter()
                            .filter(|a| group.check_contrast(a).is_ok())
                            .flat_map(|a| group.cited_targets(a, &definitions))
                            .collect();
                        for article in articles.iter().filter(|a| cited.contains(&a.key)) {
                            let targets = group.cited_targets(article, &definitions);
                            if !targets.is_disjoint(&covered)
                                && !report.source_edits.contains(&article.key)
                            {
                                report.allow_source_edit(article);
                                let overlap = targets
                                    .intersection(&covered)
                                    .map(|(_, target)| target.as_str())
                                    .collect::<Vec<_>>()
                                    .join("、");
                                report.messages.push(format!(
                                    "文章 {} 需保留 {name} → {callee}，收窄引文及对应问题，避免重复其他对照篇已覆盖的 {overlap}",
                                    article.key
                                ));
                            }
                        }
                    }
                    report.edits.extend(cited);
                    for issue in errors {
                        let message = compact(&issue)?;
                        if reported_fields.insert(message.clone()) {
                            report.messages.push(message);
                        }
                    }
                    if reported_contrast {
                        continue;
                    }
                    reported_contrast = true;
                    report.messages.push(format!("{name} → {callee} 的 branch 篇需在同一篇给出匹配的两组条件和观察点（contrast）。{}",group.experiment.as_deref().unwrap_or_default()));
                } else {
                    report
                        .issues
                        .insert(Gap::Call(name.clone(), callee.clone()));
                    report.missing.insert(name.clone());
                    for article in candidates {
                        if first || sources(article).any(|s| s.symbol == *name) {
                            report.allow_source_edit(article);
                        }
                    }
                    if first {
                        if let Some(article) = articles.first() {
                            if sites.len() == 1 && !route.unresolved.contains(&format!("{name} -> {callee}")) {
                                report.entry_call = Some((article.key.clone(), Source {
                                    path: path.to_owned(), symbol: name.clone(),
                                    start: line, end: line, definition: None,
                                }));
                            }
                            report.messages.push(format!(
                                "入口必须位于主流程首篇。可修改 {} 并增补入口引文，同步调整标题、问题与实验以讲清入口。若原篇主题不同，优先插入独立入口篇，coverage.stages 用 [\"entry\"]，不需要对照实验。入口引文可用 {}。",
                                article.key,
                                json!({"path":path, "symbol":name, "start":line,"end":line})
                            ));
                        }
                    }
                    report.call_messages.push((name.clone(), report.messages.len()));
                    report.messages.push(format!(
                        "{}需引用 {name} → {callee} 的调用点 {path}:{line}",
                        if first {
                            "第一篇"
                        } else if compare {
                            "含 contrast 的 branch 篇"
                        } else {
                            ""
                        }
                    ));
                }
            }
        }
    }
    // A valid citation in a different article may satisfy the edge, but
    // must not hide a bogus case explicitly declared on this article.
    for article in articles {
        let Some(c) = &article.coverage else { continue };
        let declared = c.case_id.is_some()
            || c.expected.is_some()
            || c.contrast
                .as_ref()
                .is_some_and(|other| other.case_id.is_some() || other.expected.is_some());
        if !declared || report.edits.contains(&article.key) {
            continue;
        }
        let groups = route.experiment_groups(article);
        let selected = route.selected_pair(article);
        if selected.as_ref().is_some_and(|pair| pair.group.check_contrast(article).is_ok()) {
            continue;
        }
        // The required branch citations are already accounted for above.
        // An entry/result article may refer to a trial without owning its pair.
        let issue = selected.map(|pair| pair.group).or_else(|| groups.first().copied())
            .filter(|_| c.stages.iter().any(|stage| stage == "branch"))
            .and_then(|g| g.check_contrast(article).err().flatten())
            .unwrap_or_else(|| {
                json!({"article":article.key,"field":"coverage.case_id",
                "code":"UNEXPECTED_CASE","expected":null,"actual":c.case_id,"retryable":true,
                "hint":"本篇无需声明这组实验。保留现有阶段、条件与观察点，将误填的 case_id 和 expected 设为 null，对照侧如有误填也一并清除"})
            });
        report.messages.push(compact(&issue)?);
        report.issues.insert(Gap::DeclaredCase(article.key.clone()));
        report.edits.insert(article.key.clone());
    }
    Ok(report)
}

// A recorded loop metric means the engine already charged the rejection
// and scheduled a repair. Never charge the same check twice on resume.
pub(crate) fn pending_gap_repair(
    completed: &[(String, Option<String>, String)],
    metric: Option<i64>,
    draft: &str,
    survey: &str,
) -> bool {
    let Some((step, _, verdict)) = completed.last() else {
        return false;
    };
    if step != "check" || metric.is_none() {
        return false;
    }
    gap_review(draft, survey, verdict)
        .and_then(|r| r.gap_repair)
        .is_some_and(|report| Some(report.issues.len() as i64) == metric)
}

pub(crate) fn gap_review(draft: &str, survey: &str, verdict: &str) -> Option<OutlineReview> {
    let reason = verdict.strip_prefix("VERDICT: REJECT\n链路缺口\n")?;
    let outline: Outline = decode(draft).ok()?;
    let survey: Survey = decode(survey).ok()?;
    let report = gaps(&survey, &outline).ok()?;
    // Older checkpoints predate the numeric progress marker.
    let body = report.messages.join("\n");
    if report.messages.is_empty()
        || (reason != body && reason != format!("剩余缺口数 {}\n{body}", report.issues.len()))
    {
        return None;
    }
    Some(OutlineReview {
        followups: Default::default(),
        replaces_invalid: false,
        issues: vec![],
        resolutions: vec![],
        ledger: None,
        levels: None,
        base: outline_version(draft),
        approved: false,
        evidence_only: false,
        articles: Some(report.edits.iter().cloned().collect()),
        requests: vec![],
        withdraw: vec![],
        reason: reason.into(),
        gap_repair: Some(report),
        check_parent: None,
        citation_repair: None,
    })
}

pub(super) const INSERT_GUIDE: &str = r#"缺少机制时可只补篇并传 articles 空数组。在顶层增加 "insertions":[{"anchor":"原篇key","position":"before","article":{...}}]。position 取 before 或 after。仅在 before 且新篇是原篇阅读先修时可在该插入项设置 "prerequisite":true，不会增加原篇的写作依赖。article 必须为完整新篇，含新 key、title、question、source、supporting_sources、after、write_after、coverage。每处引文含 path、symbol、start、end，连续 1–24 行。coverage 含 stages（entry、branch、state、result 中 1–2 项）、condition、observe。branch 另含 contrast 对象，给出不同的 condition 和 observe，说明默认和对照路径如何复现。"#;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
enum Position {
    #[default]
    #[serde(skip)]
    Automatic,
    Before,
    After,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Insertion {
    #[serde(default)]
    anchor: String,
    #[serde(default)]
    position: Position,
    #[serde(default)]
    prerequisite: bool,
    pub(super) article: Article,
}

const REPAIR_FEEDBACK: &str = "_book_repair_feedback";
const MAX_FEEDBACK_BYTES: usize = 8192;

// Snapshot-only diagnostics. Never use these to grant edit permissions,
// count gaps or bind a verdict. The next outline_snapshot drops them.
pub(super) fn append_repair_feedback(draft: &str, prompt: &mut String) {
    let Ok(snapshot) = decode::<Value>(draft) else {
        return;
    };
    let Some(notes) = snapshot.get(REPAIR_FEEDBACK).and_then(Value::as_array) else {
        return;
    };
    if let Ok(text) = compact(notes) {
        if text.len() <= MAX_FEEDBACK_BYTES {
            prompt
                .push_str("\n上批未写入的修改及校验原因（下标对应上批候选补丁，仅修复当前缺口）\n");
            prompt.push_str(&text);
        }
    }
}

// A failed batch may contain independent, complete fixes. Keep the original
// order and validate every candidate against the same draft and permissions.
// Only the last accepted snapshot leaves this function.
pub(super) fn recover_batch(
    raw: &str,
    draft: &str,
    permissions: &Gaps,
    survey: &Survey,
    batch_error: &str,
    mut apply: impl FnMut(&str) -> Result<String, String>,
) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Batch {
        #[serde(default)]
        articles: Vec<Value>,
        #[serde(default)]
        insertions: Vec<Value>,
    }
    let batch: Batch = decode(raw).ok()?;
    let count = batch.articles.len() + batch.insertions.len();
    if !(2..=24).contains(&count) {
        return None;
    }
    let original: Outline = decode(draft).ok()?;
    let existing: BTreeSet<_> = outline_articles(&original)
        .map(|a| a.key.as_str())
        .collect();
    let mut keys = BTreeMap::new();
    for (i, edit) in batch.articles.iter().enumerate() {
        let key = edit["key"].as_str()?;
        // An ambiguous or unauthorized batch is rejected as a whole.
        if !permissions.edits.contains(key)
            || keys.insert(key, i).is_some()
            || (permissions.coverage_only(key)
                && edit
                    .as_object()?
                    .keys()
                    .any(|k| k != "key" && k != "coverage"))
        {
            return None;
        }
    }
    let offset = batch.articles.len();
    for (i, item) in batch.insertions.iter().enumerate() {
        let key = item["article"]["key"].as_str()?;
        if existing.contains(key) || keys.insert(key, offset + i).is_some() {
            return None;
        }
    }

    // Treat connected edits as a unit, including an edited anchor whose
    // reading prerequisites would change. Neighbours alone are independent.
    let mut groups: Vec<_> = (0..count).collect();
    for (i, item) in batch.insertions.iter().enumerate() {
        let article = &item["article"];
        let mut connect = |key: &str| {
            if let Some(&j) = keys.get(key) {
                let (from, to) = (groups[offset + i], groups[j]);
                for group in &mut groups {
                    if *group == from {
                        *group = to;
                    }
                }
            }
        };
        for field in ["after", "write_after"] {
            for dep in article[field].as_array().into_iter().flatten() {
                connect(dep.as_str()?);
            }
        }
        if item["prerequisite"] == true {
            connect(item["anchor"].as_str()?);
        }
    }
    let mut tried = BTreeSet::new();
    let mut accepted = BTreeSet::new();
    let mut rejected = Vec::new();
    let mut snapshot = None;
    for &group in &groups {
        if !tried.insert(group) {
            continue;
        }
        let keep = |i: usize| groups[i] == group || accepted.contains(&groups[i]);
        let articles: Vec<_> = batch
            .articles
            .iter()
            .enumerate()
            .filter_map(|(i, a)| keep(i).then_some(a))
            .collect();
        let insertions: Vec<_> = batch
            .insertions
            .iter()
            .enumerate()
            .filter_map(|(i, a)| keep(offset + i).then_some(a))
            .collect();
        let result = if articles.len() + insertions.len() == count {
            // The complete batch already failed. Reuse its diagnostic.
            Err(batch_error.to_owned())
        } else {
            let candidate = compact(&json!({"articles":articles,"insertions":insertions})).ok()?;
            apply(&candidate)
        };
        match result {
            Ok(merged) => {
                accepted.insert(group);
                snapshot = Some(merged);
            }
            Err(error) => rejected.push((group, error)),
        }
    }
    // Recovery may checkpoint progress but must never silently approve a
    // batch that also tried to add redundant or unrelated material.
    let snapshot = snapshot?;
    let remaining = gaps(survey, &decode(&snapshot).ok()?).ok()?;
    if remaining.issues.is_empty() {
        return None;
    }
    let mut notes = Vec::new();
    let mut budget = MAX_FEEDBACK_BYTES - 2;
    for (group, error) in rejected {
        let failed = keys
            .iter()
            .filter_map(|(&name, &i)| {
                (groups[i] == group
                    && (remaining.edits.contains(name)
                        || (i >= offset && !remaining.missing.is_empty() && key(name))))
                .then_some(name)
            })
            .collect::<Vec<_>>();
        if failed.is_empty() {
            continue;
        }
        // A verdict can also list unrelated gaps which later groups fixed.
        // Keep only field diagnostics for this group, never the rejected patch.
        let reason = if error.starts_with("链路缺口\n") {
            error
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|issue| {
                    issue["article"]
                        .as_str()
                        .is_some_and(|k| failed.contains(&k))
                })
        } else {
            Some(Value::String(error.chars().take(512).collect()))
        };
        let Some(reason) = reason else { continue };
        let note = json!({"articles":failed, "error":reason});
        let size = compact(&note).ok()?.len() + 1;
        if size > budget {
            continue;
        }
        budget -= size;
        notes.push(note);
    }
    if notes.is_empty() {
        return Some(snapshot);
    }
    let mut saved: Value = decode(&snapshot).ok()?;
    saved[REPAIR_FEEDBACK] = Value::Array(notes);
    encode(&saved).ok()
}

pub(super) fn insert(
    outline: &mut Outline,
    scope: &[String],
    insertions: Vec<Insertion>,
) -> Result<(), String> {
    if insertions.is_empty() {
        return Ok(());
    }
    if outline_articles(outline).count() + insertions.len() > MAX_BOOK_ARTICLES {
        return Err("补篇后超过 24 篇".into());
    }
    let mut before = BTreeMap::<String, Vec<Article>>::new();
    let mut after = BTreeMap::<String, Vec<Article>>::new();
    let mut prerequisites = BTreeMap::<String, Vec<String>>::new();
    for item in insertions {
        if !scope.contains(&item.anchor) {
            return Err("插入位置超出修订范围".into());
        }
        if item.prerequisite {
            if !matches!(item.position, Position::Before) {
                return Err("阅读先修只能插在原篇之前".into());
            }
            prerequisites
                .entry(item.anchor.clone())
                .or_default()
                .push(item.article.key.clone());
        }
        let map = match item.position {
            Position::Automatic => return Err("缺少插入方向".into()),
            Position::Before => &mut before,
            Position::After => &mut after,
        };
        map.entry(item.anchor).or_default().push(item.article);
    }
    for chapter in outline.parts.iter_mut().flat_map(|p| &mut p.chapters) {
        for mut article in std::mem::take(&mut chapter.articles) {
            if let Some(keys) = prerequisites.remove(&article.key) {
                article.freeze_writing_dependencies();
                article.after.extend(keys);
            }
            let key = &article.key;
            let following = after.remove(key).unwrap_or_default();
            chapter
                .articles
                .extend(before.remove(key).unwrap_or_default());
            chapter.articles.push(article);
            chapter.articles.extend(following);
        }
    }
    if !before.is_empty() || !after.is_empty() {
        return Err("插入位置不存在".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Legacy experiment fixtures, never loaded by production.
    #[derive(Deserialize)]
    struct Profile {
        #[serde(default)]
        probes: BTreeMap<String, Probe>,
        groups: Vec<Group>,
    }

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        for i in 0..10 {
            let code = match i {
                0 => "fn main() { step1(); }".to_string(),
                9 => "fn step9() {}".to_string(),
                _ => format!("fn step{i}() {{\n step{}();\n}}", i + 1),
            };
            std::fs::write(cwd.join(format!("f{i}.rs")), code).unwrap();
        }
        git(cwd, &["add", "."]).unwrap();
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
                "Pin route",
            ],
        )
        .unwrap();
        std::fs::write(cwd.join("f8.rs"), "fn changed() {}").unwrap();
        dir
    }

    #[test]
    fn receiver_calls_do_not_create_free_function_cycles_or_hide_real_edges() {
        let repo = tempfile::tempdir().unwrap();
        let cwd = repo.path();
        git(cwd, &["init", "-q"]).unwrap();
        let raw = "fn parse(s: &str) -> u32 { s.parse().unwrap_or(0) }\nfn relay(s: &str) { let _ = s.parse().unwrap_or(0u32); parse(s); }\nfn nested() { nested(); }\nstruct Boxed;\nimpl Boxed { fn check(&self) {} fn invoke(&self) { self.check(); } }\nfn positive(x: i32) -> bool { x > 0 }";
        std::fs::write(cwd.join("lib.rs"), raw).unwrap();
        git(cwd, &["add", "lib.rs"]).unwrap();
        let tree = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        let mut files = BTreeMap::new();
        discover(cwd, tree.trim(), &["lib.rs".into()], "阅读源码", &mut files, vec![]).unwrap();
        let defs = files["lib.rs"]["result"]["definitions"].as_array().unwrap();
        let get = |name: &str| defs.iter().find(|d| d["symbol"] == name).unwrap();
        assert_eq!(get("parse")["calls"], json!([]));
        assert_eq!(get("parse")["omitted_calls"], 2);
        assert!(get("parse")["call_context"].to_string().contains("s.parse()"));
        assert_eq!(get("relay")["calls"], json!([[2, "parse"]]));
        assert!(get("positive")["call_context"].to_string().contains("x > 0"));
        assert_eq!(get("nested")["calls"], json!([[3, "nested"]]));
        assert_eq!(get("invoke")["calls"], json!([[5, "check"]]));
    }

    #[test]
    fn index_outlives_the_source_cache_and_reports_only_actual_skips() {
        let dir = fixture();
        let cwd = dir.path();
        let mut paths = vec!["f8.rs".to_owned()];
        let padding = format!("// {}\n", "x".repeat(34 * 1024));
        for i in 0..260 {
            let path = format!("pad {i}.rs");
            std::fs::write(cwd.join(&path), &padding).unwrap();
            paths.push(path);
        }
        for (path, data) in [
            ("large.rs", vec![b' '; MAX_SOURCE_BYTES + 1]),
            ("bad.rs", vec![0xff]),
            ("late.rs", b"fn late() { step8(); }".to_vec()),
        ] {
            std::fs::write(cwd.join(path), data).unwrap();
            paths.push(path.to_owned());
        }
        git(cwd, &["add", "--", "pad *.rs", "large.rs", "bad.rs", "late.rs"]).unwrap();
        git(cwd, &["-c", "user.name=Book", "-c", "user.email=book@example.invalid",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Pin many files"]).unwrap();
        let head = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        let mut files = BTreeMap::new();
        let route = discover(cwd, head.trim(), &paths, "跟踪 `late` 和 `step8`", &mut files, vec![]).unwrap();
        assert_eq!(route.scanned, 262);
        assert_eq!(route.skipped_files, 2);
        assert_eq!(route.skipped_paths["large.rs"], "file_too_large");
        assert_eq!(route.skipped_paths["bad.rs"], "invalid_utf8");
        assert_eq!(files["late.rs"]["result"]["definitions"][0]["symbol"], "late");
        let first = &files["f8.rs"]["result"]["definitions"][0];
        assert_eq!(first["symbol"], "step8");
        assert!(first["call_context"].to_string().contains("step9()"));
        assert!(!first.to_string().contains("changed"));
        assert!(files.len() <= MAX_ROUTE_FILES);
    }

    #[test]
    fn followup_prioritizes_value_calls_and_never_partially_admits_a_function() {
        let dir = fixture();
        let cwd = dir.path();
        let source = |lines| format!(r#"int audit(int x) {{ if(x) return 1; return 0; }}
int big(int x) {{
 if(x < 0) return 0;
{} return x;
}}
int choose(int x) {{ if(x < 0) return 0; return x; }}
int inner(int x) {{
 audit(x);
 if (big(x)) return choose(x);
 return 0;
}}
int worker(int x) {{ if(x) return inner(x); return 0; }}
int recover(int x) {{ return worker(x); }}
int route(int x, int (*fallback)(int)) {{
 if (x < 0) return fallback(x);
 return x;
}}
int serve(int x) {{ return route(x, &recover); }}"#, " x += 1;\n".repeat(lines));
        std::fs::write(cwd.join("lib.c"), source(MAX_BOOK_ARTICLES * MAX_EXCERPT)).unwrap();
        git(cwd, &["add", "lib.c"]).unwrap();
        git(cwd, &["-c", "user.name=Test", "-c", "user.email=test@example.com",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Pin frontier", "--", "lib.c"]).unwrap();
        let raw = survey_pinned(cwd, "paths=lib.c").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let scope = SourceScope::from_survey(&survey).unwrap();
        let bp = blueprint::compile(cwd, &survey).unwrap();
        let extra: Vec<_> = bp.rows.iter().filter(|r| r["record"] == "article")
            .skip(scope.followup_start.unwrap()).collect();
        assert_eq!(extra.iter().map(|r| r["source"]["symbol"].as_str().unwrap()).collect::<Vec<_>>(),
            ["choose", "audit"]);
        assert_eq!(scope.frontier_stop, None);
        assert!(!scope.planned_symbols.contains("big"));
        assert!(!scope.can_continue());
        assert!(scope.deferred_calls.iter().any(|d| d.callee == "big" && d.reason == "exceeds_volume"));
        assert!(scope.summary().contains("超过单卷容量"));
        assert!(extra[0]["_proof"][0]["code"].is_string());
        assert!(extra.iter().all(|r| r.get("title").is_none() && r.get("question").is_none()));

        // Too large for the remaining slots, but fits a fresh continuation.
        std::fs::write(cwd.join("lib.c"), source(500)).unwrap();
        git(cwd, &["-c", "user.name=Test", "-c", "user.email=test@example.com",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Fit next volume", "--", "lib.c"]).unwrap();
        let raw = survey_pinned(cwd, "paths=lib.c").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let scope = SourceScope::from_survey(&survey).unwrap();
        assert_eq!(scope.frontier_stop, Some(FrontierStop::NoWholeFunctionFits));
        assert!(scope.can_continue());
        assert_eq!(scope.pending_definitions.len(), 1);
        assert_eq!(scope.pending_definitions[0].symbol, "big");

        // Seven lessons exceeded the former six-slot limit, but fit this edition.
        std::fs::write(cwd.join("lib.c"), source(160)).unwrap();
        git(cwd, &["-c", "user.name=Test", "-c", "user.email=test@example.com",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Fit the whole function", "--", "lib.c"]).unwrap();
        let raw = survey_pinned(cwd, "paths=lib.c").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let scope = SourceScope::from_survey(&survey).unwrap();
        // The returned value (choose) precedes the predicate (big), and
        // all seven lessons of big remain together before the next wave.
        let first = scope.followup_start.unwrap();
        assert_eq!(scope.later_starts, [first + 8]);
        assert!(scope.pending_definitions.is_empty());
        let bp = blueprint::compile(cwd, &survey).unwrap();
        let names = bp.rows.iter().filter(|r| r["record"] == "article").skip(first)
            .map(|r| r["source"]["symbol"].as_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(names, ["choose", "big", "big", "big", "big", "big", "big", "big", "audit"]);
    }

    #[test]
    fn result_behind_a_wrapper_survives_a_full_queue_of_setup_calls() {
        let dir = fixture();
        let cwd = dir.path();
        let mut code = String::new();
        let mut setup = String::new();
        for n in 0..MAX_BOOK_ARTICLES {
            code.push_str(&format!("void init{n}(int *p) {{ *p = {n}; }}\n"));
            setup.push_str(&format!("init{n}(&x); "));
        }
        code.push_str(&format!(r#"
int lookup(int x) {{ if (x > 0) return x; return -1; }}
int relay(int x) {{ return lookup(x); }}
int inner(int x) {{
    if (x) {{ {setup} }}
    int value = relay(x);
    return value;
}}
int worker(int x) {{ if (x) return inner(x); return 0; }}
int recover(int x) {{ return worker(x); }}
int route(int x, int (*fallback)(int)) {{
    if (x < 0) return fallback(x);
    return x;
}}
int serve(int x) {{ return route(x, &recover); }}"#));
        std::fs::write(cwd.join("lib.c"), code).unwrap();
        git(cwd, &["add", "lib.c"]).unwrap();
        git(cwd, &["-c", "user.name=Test", "-c", "user.email=test@example.com",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Pin result queue", "--", "lib.c"]).unwrap();
        let raw = survey_pinned(cwd, "paths=lib.c").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let scope = SourceScope::from_survey(&survey).unwrap();
        assert_eq!(scope.frontier_stop, Some(FrontierStop::EditionFull));
        let bp = blueprint::compile(cwd, &survey).unwrap();
        let first = bp.rows.iter().filter(|r| r["record"] == "article")
            .nth(scope.followup_start.unwrap()).unwrap();
        assert_eq!(first["source"]["symbol"], "lookup");
        assert_eq!(first["supporting_sources"][0]["symbol"], "relay");
        assert!(scope.pending_definitions.iter().any(|d| d.symbol.starts_with("init")));
    }

    #[test]
    fn plain_calls_do_not_starve_a_late_branch_or_advertise_empty_volumes() {
        let dir = fixture();
        let cwd = dir.path();
        let mut code = String::new();
        let mut calls = String::new();
        for i in 0..30 {
            code.push_str(&format!("int plain{i}(int x) {{ return x; }}\n"));
            calls.push_str(&format!("plain{i}(x); "));
        }
        code.push_str("int needed(int x) { if (x) return 7; return 0; }\n");
        calls.push_str("needed(x);");
        code.push_str(&format!(r#"int inner(int x) {{ if(x) {{ {calls} }} return x; }}
int worker(int x) {{ if(x) return inner(x); return 0; }}
int recover(int x) {{ return worker(x); }}
int route(int x, int (*fallback)(int)) {{
    if (x < 0) return fallback(x);
    return x;
}}
int serve(int x) {{ return route(x, &recover); }}"#));
        std::fs::write(cwd.join("lib.c"), code).unwrap();
        git(cwd, &["add", "lib.c"]).unwrap();
        git(cwd, &["-c", "user.name=Test", "-c", "user.email=test@example.com",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Pin wide graph", "--", "lib.c"]).unwrap();
        let raw = survey_pinned(cwd, "paths=lib.c").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let scope = SourceScope::from_survey(&survey).unwrap();
        assert_eq!(scope.frontier_stop, None);
        assert!(scope.pending_definitions.is_empty());
        assert!(scope.planned_symbols.contains("needed"));
        assert!(scope.followup_start.is_some());
        assert_eq!(scope.deferred_calls.iter().filter(|d| d.reason == "non_branching").count(), 30);
        assert!(!scope.can_continue());
    }

    #[test]
    fn forwarding_paths_cite_wrappers_without_inventing_direct_calls() {
        let dir = fixture();
        let cwd = dir.path();
        let code = r#"
int choose(int x, int mode) { if (x && mode) return 7; return x; }
int bridge(int x) { return choose(x, 1); }
int relay(int x) { return bridge(x); }
int alternate(int x) { return choose(x, 0); }
void store(int *x) { *x = 3; }
void pass(int *x) { store(x); }
int not_reached(int x) { if (x) return 2; return 0; }
int changes(int x) { return not_reached(++x); }
int cycle_a(int x) { return cycle_b(x); }
int cycle_b(int x) { return cycle_a(x); }
int indirect(int x, int (*not_reached)(int)) { return not_reached(x); }
int recover(int x) {
    relay(x); alternate(x); pass(&x); changes(x); cycle_a(x);
    return indirect(x, other);
}
int route(int x, int (*fallback)(int)) {
    if (x < 0) return fallback(x);
    return x;
}
int serve(int x) { return route(x, &recover); }"#;
        std::fs::write(cwd.join("lib.c"), code).unwrap();
        git(cwd, &["add", "lib.c"]).unwrap();
        git(cwd, &["-c", "user.name=Test", "-c", "user.email=test@example.com",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Pin wrappers", "--", "lib.c"]).unwrap();
        let raw = survey_pinned(cwd, "paths=lib.c").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let scope = SourceScope::from_survey(&survey).unwrap();
        let plan = blueprint::compile(cwd, &survey).unwrap();
        assert_eq!(scope.forwarded.len(), 2);
        for (target, via) in [("choose", vec!["relay", "bridge"]), ("store", vec!["pass"])] {
            let rows = plan.rows.iter().filter(|r| r["source"]["symbol"] == target).collect::<Vec<_>>();
            assert_eq!(rows.len(), 1);
            let row = rows[0];
            assert_eq!(row["after"], json!(["lesson-3"]));
            assert_eq!(row["write_after"], row["after"]);
            let chain = &scope.forwarded[row["key"].as_str().unwrap()];
            assert_eq!(chain.iter().map(|s| s.symbol.as_str()).collect::<Vec<_>>(), via);
            assert_eq!(row["supporting_sources"], json!(chain));
        }
        for skipped in ["relay", "bridge", "alternate", "pass", "changes", "not_reached", "cycle_a", "cycle_b"] {
            assert!(!scope.planned_symbols.contains(skipped), "{skipped}");
        }
        assert_eq!(raw, survey_pinned(cwd, "paths=lib.c").unwrap());
    }

    #[test]
    fn direct_parameter_stores_are_state_lessons_with_real_callers() {
        let dir = fixture();
        let cwd = dir.path();
        let code = r#"
struct box { int count; };
void fill(int *out) { *out = 2; }
void bump(struct box *b) { b->count++; }
void set(int *out) { out[0] += 3; }
void local(int *out) { int copy = *out; copy++; }
void reset(int *out) { out = 0; }
int read_only(struct box *b) { return b->count; }
int recover(int x) {
    struct box b;
    fill(&x); bump(&b); set(&x); local(&x); reset(&x); fill(&x);
    return read_only(&b);
}
int route(int x, int (*fallback)(int)) {
    if (x < 0) return fallback(x);
    return x;
}
int serve(int x) { return route(x, &recover); }"#;
        std::fs::write(cwd.join("lib.c"), code).unwrap();
        git(cwd, &["add", "lib.c"]).unwrap();
        git(cwd, &["-c", "user.name=Test", "-c", "user.email=test@example.com",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Pin stores", "--", "lib.c"]).unwrap();
        let raw = survey_pinned(cwd, "paths=lib.c").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let scope = SourceScope::from_survey(&survey).unwrap();
        let plan = blueprint::compile(cwd, &survey).unwrap();
        for name in ["fill", "bump", "set"] {
            let rows = plan.rows.iter().filter(|row| row["source"]["symbol"] == name).collect::<Vec<_>>();
            assert_eq!(rows.len(), 1, "{name}");
            assert_eq!(rows[0]["stages"], json!(["state"]));
            assert_eq!(rows[0]["after"], json!(["lesson-3"]));
            assert_eq!(rows[0]["write_after"], rows[0]["after"]);
        }
        for name in ["local", "reset", "read_only"] {
            assert!(scope.deferred_calls.iter().any(|d| d.callee == name && d.reason == "non_branching"));
        }
        assert!(!scope.can_continue());
    }

    fn editorial_copy(bp: &blueprint::Blueprint) -> Vec<Value> {
        let mut rows = vec![];
        for (i, row) in bp.rows.iter().enumerate() {
            let anchor = row["_proof"][0]["code"].as_str().unwrap().split(|c:char| !(c.is_alphanumeric() || c == '_'))
                .find(|word| word.chars().any(|c| c.is_alphanumeric())).unwrap();
            rows.push(json!({"record":row["key"],"anchor":anchor,
                "reader":{"from":if i==0 {"base".to_owned()} else {format!("lesson-{i}")},"goal":format!("判断第{i}步的结果")},
                "title":format!("检查第{i}步"),"text":format!("第{i}步观察什么？")}));
        }
        rows
    }

    fn editorial_layout(count: usize) -> String {
        let mut chapters = vec![json!({"start":1,"title":"请求到了哪里","goal":"解释入口的工作"})];
        if count >= 3 {
            chapters.push(json!({"start":3,"title":"何时需要备用方案","goal":"解释慢路径"}));
        }
        json!({"title":"一次请求的旅程","promise":"读懂一次请求",
            "part":"如何交接请求","goal":"判断请求去向","chapters":chapters}).to_string()
    }

    // Exercise the real record decoder and fixed plan without model prose.
    fn operation_fixture(cwd: &Path, raw: &str, survey: &Survey) -> Outline {
        let bp = blueprint::compile(cwd, survey).unwrap();
        let (_, decoder) = records::graph_planner(cwd, raw).unwrap();
        let copy = editorial_copy(&bp);
        let value = decoder(&copy[..copy.len().min(records::BATCH)]).unwrap();
        let mut draft = records::Draft::start(cwd, &value.to_string(), raw).unwrap().unwrap();
        for cards in copy.chunks(records::BATCH).skip(1) {
            assert!(!draft.apply(&json!({"cards":cards}).to_string()).unwrap());
        }
        assert!(!draft.apply(&editorial_layout(copy.len())).unwrap());
        let mut outline = draft.into_test_outline();
        for a in outline.parts.iter_mut().flat_map(|p| &mut p.chapters).flat_map(|c| &mut c.articles) {
            a.coverage = Some(serde_json::from_value(json!({
                "stages":value["_outline_plan"]["stages"][&a.key],
                "condition":"输入一个整数", "observe":"核对返回值"
            })).unwrap());
        }
        operation::validate(survey, &outline).unwrap();
        outline
    }

    #[test]
    #[ignore = "requires a pinned Git checkout supplied in LATTE_SURVEY_REPO"]
    fn inspect_pinned_operation() {
        let cwd = std::path::PathBuf::from(std::env::var_os("LATTE_SURVEY_REPO").unwrap());
        let topic = std::env::var("LATTE_SURVEY_TOPIC").unwrap_or_default();
        let raw = survey_pinned(&cwd, &topic).unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let scope = SourceScope::from_survey(&survey).unwrap();
        let outline = operation_fixture(&cwd, &raw, &survey);
        println!("scope: {} {:?}", outline_articles(&outline).count(), scope.frontier_stop);
        println!("{}", scope.summary());
        for a in outline_articles(&outline) {
            println!("{} {} {}..{}", a.key, a.source.symbol, a.source.start, a.source.end);
        }
        println!("pending: {:?}", scope.pending_definitions.iter().map(|p| &p.symbol).collect::<Vec<_>>());
        assert_eq!(raw, survey_pinned(&cwd, &topic).unwrap());
    }

    fn pin_deep_chain(cwd: &Path, end: usize) {
        let mut code = format!("int step{end}(int x) {{ if(x) return 1; return 0; }}\n");
        for i in (0..end).rev() {
            if i == 20 {
                code.push_str("int relay(int x) { return step21(x); }\n");
                code.push_str("int step20(int x) { if(x) return relay(x); return 0; }\n");
            } else {
                code.push_str(&format!("int step{i}(int x) {{ if(x) return step{}(x); return 0; }}\n", i+1));
            }
        }
        code.push_str(r#"int recover(int x) { return step0(x); }
int route(int x, int (*fallback)(int)) {
    if (x < 0) return fallback(x);
    return x;
}
int serve(int x) { return route(x, &recover); }"#);
        std::fs::write(cwd.join("lib.c"), code).unwrap();
        git(cwd, &["rm", "-q", "--cached", "*.rs"]).unwrap();
        git(cwd, &["add", "lib.c"]).unwrap();
        git(cwd, &["-c", "user.name=Test", "-c", "user.email=test@example.com",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Pin chain"]).unwrap();
    }

    #[test]
    fn preview_bounds_long_chains_without_publishing_synthetic_ids() {
        let dir = fixture();
        pin_deep_chain(dir.path(), 120);
        let raw = survey_pinned(dir.path(), "paths=lib.c").unwrap();
        assert!(!raw.contains("preview-"));
        let scope = SourceScope::from_survey(&decode(&raw).unwrap()).unwrap();
        assert!(scope.can_continue());
        let plan = json!(scope.continuation);
        assert_eq!(plan["stop"], "window_full");
        let volumes = plan["volumes"].as_array().unwrap();
        assert_eq!(volumes.len(), 3);
        let mut seen = scope.planned_symbols.clone();
        for v in volumes {
            assert_eq!(v["articles"], MAX_BOOK_ARTICLES);
            for symbol in v["symbols"].as_array().unwrap() {
                assert!(seen.insert(symbol.as_str().unwrap().to_owned()));
            }
        }
    }

    #[test]
    fn deep_chain_stops_at_edition_limit_and_preserves_the_next_call() {
        let dir = fixture();
        let cwd = dir.path();
        pin_deep_chain(cwd, 50);
        let raw = survey_pinned(cwd, "paths=lib.c").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let scope = SourceScope::from_survey(&survey).unwrap();
        assert_eq!(scope.planned_symbols.len(), MAX_BOOK_ARTICLES);
        assert_eq!(scope.followup_start, Some(5));
        assert_eq!(scope.later_starts, (6..MAX_BOOK_ARTICLES).collect::<Vec<_>>());
        let [next] = scope.pending_definitions.as_slice() else { panic!("expected one pending target") };
        assert_eq!(scope.frontier_stop, Some(FrontierStop::EditionFull));
        assert_eq!(next.symbol, "step21");
        assert_eq!(next.callers, ["lesson-24"]);
        assert_eq!(survey_pinned(cwd, "paths=lib.c").unwrap(), raw);

        let save = |raw: &str, id: &str| {
            let survey: Survey = decode(raw).unwrap();
            let outline = operation_fixture(cwd, raw, &survey);
            let book = Book {
                source_scope: SourceScope::from_survey(&survey),
                schema_version: SCHEMA, revision: survey.revision, format: survey.format,
                outline, review_sources: None, argument_calls: BTreeMap::new(), comparison_inputs: BTreeMap::new(), migration: None,
            };
            atomic_write(cwd, &book_store(id), &encode(&book).unwrap()).unwrap();
            book
        };
        let mut first = save(&raw, "first");
        let second = survey_pinned(cwd, "--continue first").unwrap();
        assert_eq!(second, survey_pinned(cwd, "--continue first").unwrap());
        let next = save(&second, "second");
        let preview = &first.source_scope.as_ref().unwrap().continuation;
        let projected = json!(preview);
        assert_eq!(projected["volumes"].as_array().unwrap().len(), 2);
        assert_eq!(projected["volumes"][0]["number"], 2);
        assert_eq!(projected["volumes"][0]["articles"], outline_articles(&next.outline).count());
        assert_eq!(projected["volumes"][0]["symbols"][0], "step21");
        assert_eq!(projected["volumes"][1]["number"], 3);
        assert_eq!(projected["stop"], "queue_empty");
        assert!(!scope.planned_symbols.contains("step21"));
        assert_eq!(next.outline.title, "一次请求的旅程");
        let entry = outline_articles(&next.outline).next().unwrap();
        assert!(excerpt(cwd, &next.revision, &entry.source).unwrap().join(" ").contains("relay"));
        assert!(!entry.question.contains("step21"));
        assert!(!next.outline.title.contains("返回"));
        assert!(!next.outline.promise.contains("返回路径"));
        let scope = next.source_scope.unwrap();
        assert_eq!(scope.forwarded["lesson-2"][0].symbol, "relay");
        assert_eq!(scope.volume.unwrap().links["lesson-2"], ["first/lesson-24"]);
        assert!(scope.planned_symbols.contains("step21"));
        assert!(!scope.planned_symbols.contains("step19"));
        let third = survey_pinned(cwd, "--continue second").unwrap();
        let last = save(&third, "third").source_scope.unwrap();
        assert_eq!(json!(scope.continuation)["volumes"][0], projected["volumes"][1]);
        assert!(last.continuation.is_none());
        assert_eq!(last.volume.unwrap().number, 3);
        assert!(last.planned_symbols.contains("step50"));
        assert!(survey_pinned(cwd, "--continue third").unwrap_err().contains("没有待展开"));
        assert_eq!(raw, survey_pinned(cwd, "paths=lib.c").unwrap());
        let mut forged = json!(&first);
        forged["source_scope"]["continuation"]["volumes"][0]["symbols"][0] = json!("invented");
        atomic_write(cwd, &book_store("first"), &encode(&forged).unwrap()).unwrap();
        assert_eq!(survey_pinned(cwd, "--continue first").unwrap(), second);
        first.source_scope.as_mut().unwrap().pending_definitions[0].start += 1;
        atomic_write(cwd, &book_store("first"), &encode(&first).unwrap()).unwrap();
        assert!(survey_pinned(cwd, "--continue second").unwrap_err().contains("无法重现"));
        first.revision = "old".into();
        atomic_write(cwd, &book_store("first"), &encode(&first).unwrap()).unwrap();
        assert!(survey_pinned(cwd, "--continue second").unwrap_err().contains("版本不同"));
    }

    #[test]
    fn recursive_operation_drains_waves_and_replays_each_boundary() {
        let dir = fixture();
        let cwd = dir.path();
        let code = format!(
            r#"int recover(int x);
int plain(int x) {{ return x; }}
int last(int x) {{ if(x) return plain(x); return 0; }}
int later(int x) {{ if(x) return last(x); return 0; }}
int inner(int x) {{
    if (x > 0) {{
        plain(x);
{}        x = later(x);
    }}
    return recover(x);
}}
int worker(int x);
int recover(int x) {{ return worker(x); }}
int route(int x, int (*fallback)(int)) {{
    if (x < 0) return fallback(x);
    return x;
}}
int serve(int x) {{ return route(x, &recover); }}"#,
            "        x += 1;\n".repeat(26)
        );
        std::fs::write(cwd.join("lib.c"), code).unwrap();
        std::fs::write(cwd.join("worker.c"),
            "int inner(int x);\nint worker(int x) {\n if (x) return inner(x);\n return inner(0);\n}").unwrap();
        git(cwd, &["add", "lib.c", "worker.c"]).unwrap();
        git(cwd, &["-c", "user.name=Test", "-c", "user.email=test@example.com",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Pin recursive graph", "--", "lib.c", "worker.c"]).unwrap();
        let raw = survey_pinned(cwd, "paths=lib.c,worker.c").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let bp = blueprint::compile(cwd, &survey).unwrap();
        let articles: Vec<_> = bp.rows.iter().filter(|r| r["record"] == "article").collect();
        let symbols: Vec<_> = articles.iter().map(|r| r["source"]["symbol"].as_str().unwrap()).collect();
        assert_eq!(symbols, ["serve", "route", "recover", "worker", "inner", "inner", "later", "last"]);
        assert_eq!(articles[3]["source"]["path"], "worker.c");
        let scope = SourceScope::from_survey(&survey).unwrap();
        assert_eq!(scope.followup_start, Some(6));
        assert_eq!(articles[6]["after"], json!(["lesson-5"]));
        assert_eq!(scope.later_starts, [7]);
        assert_eq!(scope.frontier_stop, None);
        assert_eq!(articles[7]["after"], json!(["lesson-7"]));
        assert_eq!(articles[7]["write_after"], articles[7]["after"]);
        assert_eq!(scope.planned_symbols.len(), 7);
        assert!(scope.summary().contains("7 个函数"));
        assert!(scope.pending_definitions.is_empty());
        assert!(scope.deferred_calls.iter().any(|d| d.caller == "last"
            && d.callee == "plain" && d.reason == "non_branching"));
        let mut legacy: Value = serde_json::from_str(&raw).unwrap();
        legacy["route"].as_object_mut().unwrap().remove("later_starts");
        let legacy: Survey = decode(&legacy.to_string()).unwrap();
        assert_eq!(next_wave(&legacy, 0), Some(6));
        assert_eq!(next_wave(&legacy, 6), None);
        let branch = articles[4];
        assert_eq!(branch["after"], json!([articles[3]["key"]]));
        assert_eq!(branch["write_after"], branch["after"]);
        assert_eq!(branch["source"]["end"].as_u64().unwrap() + 1,
            branch["supporting_sources"][0]["start"].as_u64().unwrap());
        assert!(!survey.route.as_ref().unwrap().deferred_calls.iter()
            .any(|d| d.caller == "later" && d.callee == "last" && d.reason == "depth"));
        let (_, decoder) = records::graph_planner(cwd, &raw).unwrap();
        let copy = editorial_copy(&bp);
        let first = decoder(&copy[..records::BATCH]).unwrap();
        let start = || records::Draft::start(cwd, &first.to_string(), &raw).unwrap().unwrap();
        let rows: Vec<_> = articles.iter().enumerate().map(|(i, article)| {
            let mut coverage = json!({"stages":article["stages"],
                "condition":format!("输入第{i}项"),"observe":format!("记录第{i}步输出")});
            if article["stages"].as_array().unwrap().iter().any(|s| s == "branch") {
                coverage["contrast"] = json!({"condition":format!("输入负数第{i}项"),
                    "observe":format!("返回第{i}项错误")});
            }
            json!({"key":article["key"],"coverage":coverage})
        }).collect();
        let batch = |range: std::ops::Range<usize>| json!({"articles":&rows[range]}).to_string();
        let mut draft = start();
        assert!(draft.editing());
        assert!(!draft.advance_fixed().unwrap());
        assert!(draft.finish().is_err());
        assert!(draft.apply(&batch(0..4)).is_err());
        let layout = editorial_layout(copy.len());
        assert!(draft.apply(&layout).is_err());
        let before = draft.prompt(cwd);
        assert!(before.contains("lesson-8") && before.contains("判断第0步的结果"));
        assert!(!before.contains("判断第4步的结果"));
        assert!(!before.contains(r#""record":"lesson-1""#));
        let mut future = json!({"cards":&copy[4..]});
        future["cards"][0]["reader"]["from"] = json!("lesson-6");
        assert!(draft.apply(&future.to_string()).unwrap_err().contains("reader.from"));
        assert!(draft.apply(&json!({"cards":&copy[..4]}).to_string()).is_err());
        assert_eq!(draft.prompt(cwd), before);
        let cards = json!({"cards":&copy[4..]}).to_string();
        assert!(!draft.apply(&cards).unwrap());
        assert!(!draft.apply(&layout).unwrap());
        assert!(!draft.editing());
        assert!(!draft.apply(&batch(0..4)).unwrap());
        assert!(!draft.final_batch());
        assert!(draft.apply(&batch(4..7)).is_err(), "must not cross the wave boundary");
        assert!(!draft.apply(&batch(4..6)).unwrap());
        assert!(!draft.final_batch());
        assert!(draft.apply(&batch(6..8)).is_err());
        assert!(!draft.apply(&batch(6..7)).unwrap());
        assert!(draft.final_batch());
        assert!(draft.apply(&batch(7..8)).unwrap());
        let mut replay = start();
        replay.apply(&cards).unwrap();
        replay.apply(&layout).unwrap();
        for range in [0..4, 4..6, 6..7, 7..8] {
            replay.apply(&batch(range)).unwrap();
        }
        assert_eq!(draft.finish().unwrap(), replay.finish().unwrap());

        // The last two lessons explain a branch in lesson 5. They can be
        // read before 6 while the actual experiment waves remain unchanged.
        let mut reordered = start();
        let mut cards: Value = decode(&cards).unwrap();
        cards["cards"][2]["reader"]["from"] = json!("lesson-5");
        reordered.apply(&cards.to_string()).unwrap();
        let mut edit: Value = decode(&layout).unwrap();
        for c in edit["chapters"].as_array_mut().unwrap() {
            c.as_object_mut().unwrap().remove("start");
            c["bridge"] = json!("刚才输入的数去了哪里？");
        }
        for order in [
            vec![1,2,3,4,5,7,8], vec![1,2,3,4,5,7,7,6],
            vec![1,2,3,4,5,8,7,6], vec![1,2,3,4,5,7,9,6],
        ] {
            edit["chapters"][0]["lessons"] = json!(&order[..2]);
            edit["chapters"][1]["lessons"] = json!(&order[2..]);
            assert!(reordered.apply(&edit.to_string()).is_err());
            assert!(reordered.editing());
        }
        edit["chapters"][1]["lessons"] = json!([3,4,5,7,8,6]);
        edit["chapters"][1]["start"] = json!(3);
        assert!(reordered.apply(&edit.to_string()).is_err());
        edit["chapters"][1].as_object_mut().unwrap().remove("start");
        let mut grouped = edit.clone();
        let chapters = grouped["chapters"].as_array_mut().unwrap();
        for c in chapters.iter_mut() {
            c.as_object_mut().unwrap().remove("lessons");
        }
        chapters[0]["topics"] = json!([{"question":"负数交给谁？","lessons":[1,2],"aside":false}]);
        chapters[1]["topics"] = json!([
            {"question":"负数怎么变成正数？","lessons":[3,4,5]},
            {"question":"还要再算几次？","lessons":[7,8],"gap":"为什么可以重复调用？"},
            {"question":"哪些情况要额外处理？","lessons":[6],"aside":true}
        ]);
        for (pointer,value) in [
            ("/chapters/0/topics/0/lessons",json!([1])),
            ("/chapters/0/topics/0/lessons",json!([1,2,3])),
            ("/chapters/0/topics/0/aside",json!(true)),
            ("/chapters/1/topics/0/question",json!("负数交给谁？")),
            ("/chapters/1/topics/1/gap",json!("没有依据的结论")),
            ("/chapters/1/topics/2/lessons",json!([])),
        ] {
            let mut bad = grouped.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            assert!(reordered.apply(&bad.to_string()).is_err(), "{bad}");
            assert!(reordered.editing());
        }
        // A flat long outline gets just one bounded pass, never a new order.
        let mut flat = grouped.clone();
        for (c, ids) in flat["chapters"].as_array_mut().unwrap().iter_mut()
            .zip([vec![1,2],vec![3,4,5,7,8,6]]) {
            c["topics"] = json!(ids.iter().map(|n| json!({
                "lessons":[n],"question":format!("第{n}次拿到了什么？"),"aside":*n==6,
                "gap":(*n==8).then_some("为什么可以重复调用？")
            })).collect::<Vec<_>>());
        }
        let mut second_pass = start();
        second_pass.apply(&cards.to_string()).unwrap();
        second_pass.apply(&flat.to_string()).unwrap();
        assert!(second_pass.prompt(cwd).contains("merges"));
        for ids in [vec![2,3], vec![3,5], vec![8,7], vec![8,6]] {
            let bad = json!({"merges":[{"lessons":ids,"question":"还要再算几次？"}]});
            assert!(second_pass.check(&bad.to_string()).is_err());
        }
        let patch = json!({"merges":[{"lessons":[7,8],"question":"还要再算几次？"}]});
        second_pass.apply(&patch.to_string()).unwrap();
        let projected = second_pass.into_test_outline();
        let pair = &projected.parts[0].chapters[1].articles[3..5];
        for a in pair {
            assert_eq!(a.topic.as_ref().unwrap().gap.as_deref(),Some("为什么可以重复调用？"));
        }
        let mut empty = start();
        empty.apply(&cards.to_string()).unwrap();
        empty.apply(&flat.to_string()).unwrap();
        empty.apply(r#"{"merges":[]}"#).unwrap();
        assert!(!empty.editing());
        reordered.apply(&grouped.to_string()).unwrap();
        for range in [0..4, 4..6, 6..7, 7..8] {
            reordered.apply(&batch(range)).unwrap();
        }
        let mut result: Outline = decode(&reordered.finish().unwrap()).unwrap();
        operation::validate(&survey, &result).unwrap();
        assert!(result.parts[0].chapters[0].goal.starts_with("刚才输入的数去了哪里？"));
        let original: Outline = decode(&draft.finish().unwrap()).unwrap();
        let keys: Vec<_> = outline_articles(&result).map(|a| a.key.as_str()).collect();
        assert_eq!(&keys[5..], ["lesson-7", "lesson-8", "lesson-6"]);
        let reordered_rows = &result.parts[0].chapters[1].articles;
        assert_eq!(reordered_rows[3].topic, reordered_rows[4].topic);
        assert!(reordered_rows[3].reader_context(&result).unwrap().contains("待补证「为什么可以重复调用？」"));
        assert!(reordered_rows[5].topic.as_ref().unwrap().aside);
        for a in outline_articles(&result) {
            let b = outline_articles(&original).find(|b| b.key == a.key).unwrap();
            assert_eq!(a.source, b.source);
            assert_eq!(a.coverage, b.coverage);
            assert_eq!(a.write_after, b.write_after);
        }
        result.parts[0].chapters[1].articles.swap(3,4);
        assert!(operation::validate(&survey, &result).is_err());
    }

    #[test]
    fn long_dispatch_is_stable_across_copy_edits_and_replay() {
        let dir = fixture();
        let cwd = dir.path();
        let code = format!(
            "int normalize(int x) {{ return adjust(x, 1); }}\nint recover(int x) {{ return -x; }}\nint route(int x, int (*fallback)(int)) {{\n if(x<0) return fallback(x);\n x = normalize(x);\n{} return x;\n}}\nint serve(int x) {{ return route(x, &recover); }}",
            " x += 1;\n".repeat(34)
        );
        std::fs::write(cwd.join("lib.c"),code).unwrap();
        git(cwd,&["add","lib.c"]).unwrap();
        git(cwd,&["-c","user.name=Test","-c","user.email=test@example.com",
                   "-c","core.hooksPath=/dev/null","commit","-qm","Pin route","--","lib.c"]).unwrap();
        let raw = survey_pinned(cwd, "paths=lib.c").unwrap();
        std::fs::write(cwd.join("lib.c"),"int changed(void) { return 1; }").unwrap();
        assert_eq!(raw, survey_pinned(cwd, "paths=lib.c").unwrap());
        let survey: Survey = decode(&raw).unwrap();
        let bp = blueprint::compile(cwd,&survey).unwrap();
        assert!(bp.rows.iter().any(|r| r["source"]["symbol"] == "route"
            && r["supporting_sources"][0]["symbol"] == "normalize"));
        let (_, decoder) = records::graph_planner(cwd,&raw).unwrap();
        let mut copy = editorial_copy(&bp);
        copy.truncate(records::BATCH);
        let first = decoder(&copy).unwrap();
        assert!(!first.to_string().contains("_proof"));
        let mut wrong = copy.clone();
        for key in ["lesson-1", "lesson-2", "unknown"] {
            wrong[0]["reader"]["from"] = json!(key);
            assert!(decoder(&wrong).unwrap_err().message.contains("reader.from"));
        }
        wrong[0] = copy[0].clone();
        wrong[0]["title"] = json!("传入申请字节数后，je_malloc 交给谁去取内存");
        wrong[0]["reader"]["goal"] = json!("判断调用 je_malloc 时返回的指针含义");
        wrong[1]["anchor"] = json!("foreign_call(42)");
        let problems = decoder(&wrong).unwrap_err().message;
        for defect in ["lesson-1 的 reader.goal", "lesson-1 的标题", "lesson-2 的 anchor"] {
            assert!(problems.contains(defect), "{problems}");
        }
        wrong[1] = copy[1].clone();
        wrong[0] = copy[0].clone();
        wrong[0]["anchor"] = json!("foreign_call(42)");
        assert!(decoder(&wrong).unwrap_err().message.contains("lesson-1"));
        wrong[0] = copy[0].clone();
        wrong[0]["text"] = json!("问题？后附答案。");
        assert!(decoder(&wrong).is_err());
        assert!(records::Draft::start(cwd,&first.to_string(),&raw).unwrap().is_some());
        for bad in ["lesson-1", "serve 的分支与返回", "第 42 行起的分支条件", "serve"] {
            let mut rows = copy.clone();
            rows[0]["title"] = json!(bad);
            assert!(decoder(&rows).is_err(), "{bad}");
        }
        let mut missing = copy.clone();
        missing.retain(|row| row["record"] != "lesson-1");
        assert!(decoder(&missing).is_err());
        let mut extra = copy.clone();
        extra.push(json!({"record":"topic-100","title":"扩展","text":"额外章节"}));
        assert!(decoder(&extra).is_err());
        let mut duplicate = copy.clone();
        duplicate[1]["title"] = duplicate[0]["title"].clone();
        assert!(decoder(&duplicate).is_err());
        copy.reverse();
        for row in &mut copy { row["title"] = json!(format!("另一个标题{}", row["record"])); }
        let second = decoder(&copy).unwrap();
        let get = |value:&Value| decode::<Outline>(&value["_outline_plan"]["outline"].to_string()).unwrap();
        let shape = |value:&Value| outline_articles(&get(value))
            .map(|a|json!([a.key,a.source,a.after,a.write_after])).collect::<Vec<_>>();
        assert_eq!(shape(&first),shape(&second));
        let raw_layout = editorial_layout(bp.rows.len());
        let mut outline = records::editorial::organize(&get(&first), &raw_layout).unwrap();
        let mut invalid: Value = decode(&raw_layout).unwrap();
        invalid["chapters"][1]["start"] = json!(1);
        assert!(records::editorial::organize(&get(&first), &invalid.to_string()).is_err());
        invalid["chapters"][1]["start"] = json!(3);
        invalid["chapters"][1]["articles"] = json!([]);
        assert!(records::editorial::organize(&get(&first), &invalid.to_string()).is_err());
        assert_eq!(outline.parts[0].chapters.len(),2);
        assert_eq!(outline.parts[0].chapters[0].articles[0].title, "检查第0步");
        let mut shifted: Value = decode(&raw_layout).unwrap();
        shifted["headings"] = json!({"lesson-1":"偷换主题"});
        assert!(records::editorial::organize(&get(&first), &shifted.to_string()).is_err());
        for a in outline.parts.iter_mut().flat_map(|p| &mut p.chapters).flat_map(|c| &mut c.articles) {
            assert!(a.source.end - a.source.start < MAX_EXCERPT);
            a.coverage=Some(serde_json::from_value(json!({"stages":first["_outline_plan"]["stages"][&a.key],
                "condition":"输入一个整数","observe":"核对返回值"})).unwrap());
        }
        operation::validate(&survey,&outline).unwrap();
        // An item repair must not reintroduce a private name after card validation.
        let mut repaired = get(&first);
        repaired.parts[0].chapters[0].articles[1].title = "什么时候转给 fallback_alloc".into();
        let err = validate_outline_structure(cwd, &survey, &mut repaired, &EvidenceInventory::default(),
            &mut CheckedCitations::default()).unwrap_err();
        assert!(err.message.contains("内部标识符"), "{}", err.message);
        outline.parts[0].chapters[1].key = "topic-2".into();
        assert!(operation::validate(&survey,&outline).is_err());
        outline.parts[0].chapters[1].key = "topic-3".into();
        let row = &mut outline.parts[0].chapters[0].articles[1];
        row.write_after = Some(vec![]);
        assert!(operation::validate(&survey,&outline).is_err());
        outline.parts[0].chapters[0].articles.remove(1);
        assert!(operation::validate(&survey,&outline).is_err());
        assert!(operation::active(&decode(&survey_pinned(cwd,"paths=lib.c -- 指定其他主题").unwrap()).unwrap()).is_empty());
    }

    #[test]
    fn library_forwarder_and_callback_survive_the_definition_budget() {
        let dir = fixture();
        let cwd = dir.path();
        let mut code = (0..100).map(|i| format!("int leaf{i}(void) {{ return {i}; }}\n")).collect::<String>();
        code.push_str("int slow(int n) { return n; }\nint dispatch(int n, int (*fallback)(int)) { return fallback(n); }\nint serve(int n) { return dispatch(n, &slow); }");
        std::fs::write(cwd.join("lib.c"), code).unwrap();
        git(cwd, &["add","lib.c"]).unwrap();
        git(cwd, &["-c","user.name=Test","-c","user.email=test@example.com",
                   "-c","core.hooksPath=/dev/null","commit","-qm","Pin library","--","lib.c"]).unwrap();
        let s: Survey = decode(&survey_pinned(cwd, "paths=lib.c").unwrap()).unwrap();
        let defs = indexed_definitions(&s);
        assert!(defs.len() <= MAX_ROUTE_DEFINITIONS);
        assert!(defs.contains_key("slow") && defs.contains_key("dispatch"));
        assert_eq!(call_sites(&defs, "serve", "dispatch").len(), 1);
        assert!(call_sites(&defs, "serve", "slow").is_empty());
    }

    #[test]
    fn omitted_entry_is_recovered_from_pinned_source_without_losing_evidence() {
        let dir = fixture();
        let cwd = dir.path();
        let code = format!("fn run() {{\n{} step1();\n}}\nfn helper() {{}}", "\n".repeat(30));
        std::fs::write(cwd.join("f0.rs"), code).unwrap();
        git(cwd, &["-c","user.name=Test","-c","user.email=test@example.com",
                   "-c","core.hooksPath=/dev/null","commit","-qm","Pin wrapper","--","f0.rs"]).unwrap();
        let mut survey: Survey = decode(&survey_pinned(cwd, "paths=f0.rs,f1.rs").unwrap()).unwrap();
        survey.files.get_mut("f0.rs").unwrap()["result"]["definitions"]
            .as_array_mut().unwrap().retain(|d| d["symbol"] != "run");
        std::fs::write(cwd.join("f0.rs"), "fn run() {}").unwrap();
        let mut first = article("open", 0, &["entry"]);
        first["source"] = json!({"path":"f0.rs","symbol":"helper","start":34,"end":34});
        first["title"] = json!("run 的入口");
        first["question"] = json!("run 调用了谁");
        let mut outline: Outline = serde_json::from_value(json!({"title":"跟踪请求","promise":"跟踪调用",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[first,article("finish",1,&["result"])]}]}]})).unwrap();
        let mut ambiguous: Outline = decode(&compact(&outline).unwrap()).unwrap();
        let mut duplicate: Survey = decode(&compact(&survey).unwrap()).unwrap();
        duplicate.files.get_mut("f0.rs").unwrap()["result"]["definitions"] =
            json!([{"symbol":"run"},{"symbol":"run"}]);
        assert!(entry::bind(cwd, &duplicate, &mut ambiguous, 0).is_err());
        entry::bind(cwd, &survey, &mut outline, 0).unwrap();
        entry::bind(cwd, &survey, &mut outline, 0).unwrap();
        let first = outline_articles(&outline).next().unwrap();
        assert_eq!(first.source.symbol, "run");
        assert!(excerpt(cwd, &survey.revision, &first.source).unwrap().iter().any(|l| l.contains("step1();")));
        assert_eq!(first.supporting_sources.len(), 1);
        assert_eq!(first.supporting_sources[0].symbol, "helper");
    }

    #[test]
    fn generic_writers_depend_only_on_verified_reading_handoffs() {
        let dir = fixture();
        let cwd = dir.path();
        let survey: Survey = decode(&survey_pinned(cwd, "").unwrap()).unwrap();
        let mut child = article("second", 1, &["branch"]);
        child["after"] = json!(["first"]);
        let mut independent = article("third", 3, &["result"]);
        independent["after"] = json!(["first"]);
        let mut outline: Outline = serde_json::from_value(json!({"title":"跟踪请求","promise":"跟踪调用",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[article("first",0,&["entry"]),child,independent]}]}]})).unwrap();
        let mut stages = BTreeMap::new();
        for _ in 0..2 {
            allocate_plan_calls(cwd, &survey, &mut outline, &mut stages);
        }
        let pages = &outline.parts[0].chapters[0].articles;
        assert_eq!(pages[1].writing_dependencies(), ["first"]);
        assert!(pages[2].writing_dependencies().is_empty());
    }

    #[test]
    fn library_entry_follows_source_and_declines_ambiguous_roots() {
        let dir = fixture();
        let cwd = dir.path();
        let publish = |extra: &str| {
            std::fs::write(cwd.join("f0.rs"), format!(
                "pub fn render() {{ choose(true); }}\nfn choose(b:bool) {{ if b {{ red(); }} else {{ blue(); }} }}\nfn red() {{}}\nfn blue() {{}}\n{extra}"
            )).unwrap();
            git(cwd, &["-c","user.name=Test","-c","user.email=test@example.com",
                       "-c","core.hooksPath=/dev/null","commit","-qm","Pin library","--","f0.rs"]).unwrap();
            decode::<Survey>(&survey_pinned(cwd, "paths=f0.rs").unwrap()).unwrap()
        };
        let single = publish("");
        assert_eq!(single.route.as_ref().unwrap().groups[0].entry.as_deref(), Some("render"));
        assert!(blueprint::compile(cwd, &single).is_some());
        let ambiguous = publish("pub fn preview() { choose(false); }");
        assert!(ambiguous.route.unwrap().groups.is_empty());
    }

    #[test]
    fn inferred_branch_uses_pinned_arms_and_requires_both_results() {
        let repo = fixture();
        let cwd = repo.path();
        let publish = |branch: &str| {
            std::fs::write(cwd.join("f0.rs"), format!(
                "fn main() {{ dispatch(true); }}\nfn dispatch(b:bool) {{ {branch} }}\nfn red() {{}}\nfn blue() {{}}"
            )).unwrap();
            git(cwd, &["-c","user.name=Test","-c","user.email=test@example.com",
                       "-c","core.hooksPath=/dev/null","commit","-qm","Pin fork","--","f0.rs"]).unwrap();
            survey_pinned(cwd, "").unwrap()
        };
        let raw = publish("if b { red(); } else { blue(); }");
        let s: Survey = decode(&raw).unwrap();
        assert!(s.route.as_ref().unwrap().inferred);
        let bp = blueprint::compile(cwd,&s).unwrap();
        let mut rows = vec![];
        for (i,row) in bp.rows.iter().skip(1).enumerate() {
            let id = row.get("key").and_then(Value::as_str).unwrap_or("part");
            rows.push(json!({"record":id,"title":format!("检查第{i}步"),"text":format!("步骤{i}如何执行？")}));
        }
        let (_,decoder) = records::graph_planner(cwd,&raw).unwrap();
        let plan = decoder(&rows).unwrap();
        let mut outline: Outline = serde_json::from_value(plan["_outline_plan"]["outline"].clone()).unwrap();
        let articles = &mut outline.parts[0].chapters[0].articles;
        assert_eq!(articles.len(),5);
        assert_eq!(articles[4].writing_dependencies(),["lesson-3","lesson-4"]);
        for a in articles {
            let mut c = json!({"stages":plan["_outline_plan"]["stages"][&a.key],
                "condition":format!("执行输入 {}",a.key),"observe":format!("检查结果 {}",a.key)});
            if a.source.symbol == "dispatch" && a.key != "path-summary" {
                c["contrast"] = json!({"condition":"改为另一组输入","observe":"检查另外的结果"});
            }
            a.coverage=Some(serde_json::from_value(c).unwrap());
        }
        check(&s,&outline).unwrap();
        outline.parts[0].chapters[0].articles[4].write_after = Some(vec!["lesson-3".into()]);
        assert!(check(&s,&outline).is_err());
        for body in ["red(); blue();", "if b { dispatch(false); } else { blue(); }"] {
            let raw = publish(body);
            assert!(records::graph_planner(cwd,&raw).is_none());
        }
    }

    #[tokio::test]
    async fn graph_slots_own_structure_and_reject_unverified_edges() {
        let repo = fixture();
        let cwd = repo.path();
        // A body excerpt can prove a call without containing the caller's name.
        let body = format!("fn step1() {{\n{} step2();\n}}", "\n".repeat(MAX_EXCERPT));
        std::fs::write(cwd.join("f1.rs"), body).unwrap();
        git(
            cwd,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-qm",
                "Long caller",
                "--",
                "f1.rs",
            ],
        )
        .unwrap();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups = serde_json::from_value(json!([{
            "terms":["main"],"entry":"main","compare":"step1",
            "edges":[["step2","step3"],["main","step1"],["step1","step2"]]
        }]))
        .unwrap();
        let (_, decoder) = records::graph_planner(cwd, &compact(&s).unwrap()).unwrap();
        let rows: Vec<_> = ["part","ch-1","lesson-1","lesson-2","lesson-3"]
            .iter().enumerate().rev()
            .map(|(i,id)|json!({"record":id,"title":format!("检查第{i}步"),"text":format!("第{i}步有哪些结果？")}))
            .collect();
        let plan = decoder(&rows).unwrap();
        let mut extra = rows.clone();
        extra.push(json!({"record":"lesson-4","title":"多余","text":"额外问题？"}));
        assert_eq!(decoder(&extra).unwrap(), plan);
        extra.last_mut().unwrap()["record"] = json!("lesson-04");
        assert!(decoder(&extra).is_err());
        extra.last_mut().unwrap()["record"] = json!("lesson-3");
        assert!(decoder(&extra).is_err());
        extra.remove(0);
        extra.last_mut().unwrap()["record"] = json!("lesson-4");
        assert!(decoder(&extra).is_err());
        assert!(
            plan["_outline_plan"]["outline"]["promise"]
                .as_str()
                .unwrap()
                .contains("step1")
        );
        let articles = &plan["_outline_plan"]["outline"]["parts"][0]["chapters"][0]["articles"];
        assert_eq!(articles[0]["source"]["symbol"], "main");
        assert_eq!(articles[1]["source"]["symbol"], "step1");
        assert_eq!(articles[1]["source"]["definition"]["start"], 1);
        assert!(articles[1]["source"]["start"].as_u64().unwrap() > 1);
        assert_eq!(articles[2]["after"], json!(["lesson-2"]));
        assert_eq!(articles[2]["title"], "检查第4步");
        let mut verbose = rows.clone();
        verbose[0]["title"] = json!("长".repeat(70));
        let short = decoder(&verbose).unwrap();
        let short = &short["_outline_plan"]["outline"]["parts"][0]["chapters"][0]["articles"][2];
        assert_eq!(short["title"], "跟踪 step2 的调用路径");
        assert_eq!(short["question"], articles[2]["question"]);
        assert_eq!(short["source"], articles[2]["source"]);
        assert!(decoder(&rows[1..]).is_err());
        for extra in [
            rows[0].clone(),
            json!({"record":"lesson-29","title":"另加","text":"额外"}),
            json!({"record":"book","title":"越界","text":"step9"}),
        ] {
            let mut bad = rows.clone();
            bad.push(extra);
            assert!(decoder(&bad).is_err());
        }
        let mut bad = rows;
        bad[0]["after"] = json!([]);
        assert!(decoder(&bad).is_err());
        let next = serde_json::from_value(json!({
            "terms":["detail"],"requires":"main","compare":"step4",
            "edges":[["step4","step5"],["step5","step6"]]
        }))
        .unwrap();
        s.route.as_mut().unwrap().groups.push(next);
        let blueprint = blueprint::compile(cwd, &s).unwrap();
        let outcomes: Vec<_> = blueprint.rows.iter()
            .filter(|row| row["stages"].as_array().is_some_and(|s| s.iter().any(|v| v == "result")))
            .map(|row| row["source"]["symbol"].as_str().unwrap())
            .collect();
        assert_eq!(outcomes, ["step2", "step5"]);
        let first = blueprint
            .rows
            .iter()
            .find(|row| row["key"] == "lesson-4")
            .unwrap();
        assert_eq!(first["after"], json!(["lesson-2"]));
        assert_eq!(first["write_after"], json!([]));
        s.route
            .as_mut()
            .unwrap()
            .unresolved
            .push("step1 -> step2".into());
        assert!(blueprint::compile(cwd, &s).is_none());
    }

    #[tokio::test]
    async fn comparison_grounds_only_complete_unambiguous_observation_paths() {
        let repo = fixture();
        let cwd = repo.path();
        let s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let defs = indexed_definitions(&s);
        let mut a: Article = serde_json::from_value(article("owner", 1, &["branch"])).unwrap();
        a.source = Source { path: "f0.rs".into(), symbol: "main".into(), start: 1, end: 1, definition: None };
        let mut edges = vec![
            ["main".into(), "step1".into()], ["step1".into(), "step2".into()],
            ["step2".into(), "step3".into()],
        ];
        let project = |a: &Article, edges: &[[String; 2]]| {
            observation_sources(cwd, &s, &defs, a, edges, ["step3", "step1"])
        };
        let extra = project(&a, &edges).unwrap();
        assert_eq!(extra.iter().map(|s| s.symbol.as_str()).collect::<Vec<_>>(), ["step1", "step2"]);
        a.supporting_sources = extra;
        assert!(project(&a, &edges).unwrap().is_empty());
        assert!(project(&a, &edges[..2]).is_none());
        edges.push(["main".into(), "step3".into()]);
        assert!(project(&a, &edges).is_none());
        edges.remove(2);
        assert!(project(&a, &edges).is_none()); // Not a real direct call.
        let same = observation_question("main", "step1", "step1");
        assert_eq!(same.matches("step1").count(), 1);
        assert!(!same.contains("各自走向"));
        let different = observation_question("main", "step3", "step1");
        assert!(different.contains("主实验能否观察到 step3"));
        assert!(different.contains("对照实验能否观察到 step1"));
    }

    #[test]
    fn experiment_path_requires_all_pinned_calls_and_fits_as_a_unit() {
        let repo = fixture();
        let cwd = repo.path();
        let revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        let path = [
            ["f7.rs".into(), "step7".into()],
            ["f8.rs".into(), "step8".into()],
        ];
        let mut budget = 2048;
        let steps = pinned_experiment_path(cwd, revision.trim(), &path, "step9", &mut budget).unwrap();
        assert_eq!(steps[1]["code"][1], "step9();");
        assert_eq!(steps[0]["callee"], "step8");
        let used = 2048 - budget;
        assert_eq!(used, json!({"experiment_path":steps}).to_string().len() - 1);
        let mut short = used - 1;
        assert!(pinned_experiment_path(cwd, revision.trim(), &path, "step9", &mut short).is_none());
        assert_eq!(short, used - 1);
        assert!(pinned_experiment_path(cwd, revision.trim(), &path, "changed", &mut budget).is_none());
        assert_eq!(budget, 2048 - used);
    }

    fn article(key: &str, i: usize, stages: &[&str]) -> Value {
        let name = if i == 0 {
            "main".to_string()
        } else {
            format!("step{i}")
        };
        json!({"key":key,"title":format!("检查第{i}步"),"question":format!("第{i}步如何运行？"),
            "source":{"path":format!("f{i}.rs"),"symbol":name,"start":1,"end":1},
            "after":[],"write_after":[],"coverage":{"stages":stages,"condition":format!("触发第{i}步"),"observe":format!("记录第{i}步的状态")}})
    }

    #[tokio::test]
    async fn dependency_only_global_patch_retains_independent_approvals() {
        let dir = fixture();
        let cwd = dir.path();
        let survey = survey(cwd, "").await.unwrap();
        let mut first = article("open", 0, &["entry", "branch"]);
        first["coverage"]["contrast"] = json!({"condition":"关闭缓存","observe":"读取后端"});
        let mut second = article("next", 8, &["state"]);
        second.as_object_mut().unwrap().remove("write_after");
        let mut reader = article("reader", 2, &["state"]);
        reader["after"] = json!(["next"]);
        let mut writer = article("writer", 3, &["state"]);
        writer["write_after"] = json!(["reader"]);
        let draft = json!({"title":"跟踪请求","promise":"跟踪入口","parts":[
            {"title":"开始","goal":"运行","chapters":[
                {"key":"chapter-1","title":"第一章","goal":"复现","articles":[
                    first,second,reader,writer,article("last", 1, &["result"])]}
            ]}
        ]}).to_string();
        let round = ReviewRound::new(&draft, None).unwrap();
        let mut reject = json!({"status":"revise","scope":"all","reason":"第二篇先学入口",
            "issues":[{"target":"articles.next.after","requirement":"第二篇需要入口"}],
            "approved_articles":["open","reader","writer","last"]});
        let receipt = round.bind(&reject.to_string(), &draft).unwrap();
        let repair = outline_review_for(&draft, &receipt).unwrap();
        let apply = |patch: Value| {
            repair.apply(cwd, &draft, &survey, &patch.to_string(), &Default::default(), None)
        };
        let patch = json!({"articles":[{"key":"next","after":["open"]}]});
        let mut bad = patch.clone();
        bad["articles"][0]["write_after"] = json!(["open"]);
        assert_eq!(apply(bad).unwrap(), apply(patch.clone()).unwrap());
        let forbidden = json!({"articles":[{"key":"next","write_after":["open"]}]});
        assert!(apply(forbidden).unwrap_err().contains("只读依赖"));
        let mut bad = patch.clone();
        bad["title"] = json!("无关改动");
        assert!(apply(bad).is_err());
        let next = apply(patch).unwrap();
        let revised: Outline = decode(&next).unwrap();
        let second = outline_articles(&revised).nth(1).unwrap();
        assert_eq!(second.after, ["open"]);
        assert_eq!(second.write_after.as_deref(), Some(&[][..]));
        let resumed = ReviewRound::new(&next, Some(&receipt)).unwrap();
        assert_eq!(resumed.targets, ["next", "reader", "writer"]);
        assert_eq!(ReviewRound::new(&next, None).unwrap().targets.len(), 5);
        let pass = json!({"status":"pass","reason":"已核对先修关系","approved_articles":resumed.targets,
            "resolutions":[{"id":1,"evidence":"第二篇已要求先读入口"}]});
        let approved = resumed.bind(&pass.to_string(), &next).unwrap();
        assert!(outline_review_for(&next, &approved).unwrap().complete_for(&next));

        reject["approved_articles"] = json!(["open","next"]);
        assert!(round.bind(&reject.to_string(), &draft).is_err());
        reject["approved_articles"] = json!(["open"]);
        let partial = round.bind(&reject.to_string(), &draft).unwrap();
        assert!(ReviewRound::new(&next, Some(&partial)).unwrap().targets.contains(&"last".into()));
        reject["issues"][0]["target"] = json!("promise");
        assert!(round.bind(&reject.to_string(), &draft).is_err());
    }

    #[tokio::test]
    async fn whole_book_blockers_survive_revision_supplement_and_resume() {
        let dir = fixture();
        let cwd = dir.path();
        let survey = survey(cwd, "").await.unwrap();
        let mut first = article("open", 0, &["entry", "branch"]);
        first["coverage"]["contrast"] = json!({"condition":"关闭缓存","observe":"读取后端"});
        let draft = json!({"title":"跟踪请求","promise":"跟踪全部流程","parts":[
            {"title":"开始","goal":"运行","chapters":[
                {"key":"chapter-1","title":"第一章","goal":"复现","articles":[
                    first,article("next", 8, &["state"]),article("last", 1, &["result"])]}
            ]}
        ]}).to_string();
        let round = ReviewRound::new(&draft, None).unwrap();
        let mut reject = json!({"status":"revise","scope":"all","reason":"目标和先修错误"});
        assert!(round.bind(&reject.to_string(), &draft).unwrap_err().contains("issues"));
        reject["issues"] = json!([
            {"target":"promise","requirement":"只承诺入口"},
            {"target":"articles.next.after","requirement":"第二篇先学入口"}
        ]);
        let receipt = round.bind(&reject.to_string(), &draft).unwrap();
        let repair = outline_review_for(&draft, &receipt).unwrap();
        let apply = |patch: Value| {
            repair.apply(cwd, &draft, &survey, &patch.to_string(), &Default::default(), None)
        };
        let error = apply(json!({"title":"只改书名","articles":[]})).unwrap_err();
        assert!(error.contains("promise") && error.contains("articles.next.after"));
        assert!(apply(json!({"promise":"只读入口","articles":[]})).is_err());
        let next = apply(json!({"promise":"只读入口","articles":[{"key":"next","after":["open"]}]})).unwrap();
        let review = ReviewRound::new(&next, Some(&receipt)).unwrap();
        let focus = review.focus();
        // The rejected promise remains available for rollback detection,
        // but the reviewer adjudicates only the current promise.
        assert_eq!(decode::<Value>(&next).unwrap()[REVIEW_ISSUES][0]["before"], "跟踪全部流程");
        assert!(!focus.contains("跟踪全部流程"));
        for text in ["只承诺入口", "只读入口", "第二篇先学入口", "articles.next.after"] {
            assert!(focus.contains(text));
        }
        let more = json!({"status":"need_evidence","reason":"确认入口",
            "requests":[{"article":"open","symbol":"main"}]});
        let evidence = review.bind(&more.to_string(), &next).unwrap();
        let resumed = ReviewRound::new(&next, Some(&evidence)).unwrap();
        let mut remaining = json!({"status":"revise","reason":"目标仍过宽","scope":"all",
            "issues":[reject["issues"][0]]});
        let decision = |value: &Value| resumed.bind(&value.to_string(), &next).unwrap();
        assert!(!review_narrowed(&next, &decision(&remaining)));
        remaining["resolutions"] = json!([{"id":2,"evidence":"第二篇已依赖入口"}]);
        let progress = decision(&remaining);
        assert!(review_narrowed(&next, &progress));
        assert_eq!(review_streak(&[
            ("draft".into(), None, next.clone()),
            ("review".into(), None, evidence.clone()),
            ("review".into(), None, progress.clone()),
        ], 3), 1);
        assert!(!review_narrowed(&draft, &progress));
        remaining["issues"][0]["target"] = json!("title");
        assert!(!review_narrowed(&next, &decision(&remaining)));
        remaining["issues"][0]["target"] = json!("articles.next.after");
        assert!(resumed.bind(&remaining.to_string(), &next).is_err());
        remaining["resolutions"][0]["id"] = json!(99);
        assert!(resumed.bind(&remaining.to_string(), &next).is_err());

        let mut pass = json!({"status":"pass","reason":"确认完成","approved_articles":resumed.targets});
        assert!(resumed.bind(&pass.to_string(), &next).unwrap_err().contains("resolutions"));
        for bad in [
            json!([{"id":1,"evidence":"仅核实目标"}]),
            json!([{"id":1,"evidence":"核实"},{"id":1,"evidence":"重复"}]),
            json!([{"id":1,"evidence":"核实"},{"id":3,"evidence":"未知"}]),
            json!([{"id":1,"evidence":"核实"},{"id":2,"evidence":" "}]),
        ] {
            pass["resolutions"] = bad;
            assert!(resumed.bind(&pass.to_string(), &next).is_err());
        }
        pass["resolutions"] = json!([{"id":1,"evidence":"目标缩小为入口"},
                                      {"id":2,"evidence":"第二篇依赖入口"}]);
        let accepted = resumed.bind(&pass.to_string(), &next).unwrap();
        let mut saved = outline_review_for(&next, &accepted).unwrap();
        assert!(saved.complete_for(&next));
        saved.resolutions.clear();
        assert!(outline_review_for(&next, &render_review(&saved).unwrap()).is_none());
        let again = resumed.bind(&reject.to_string(), &next).unwrap();
        let patch = json!({"promise":"跟踪全部流程","articles":[{"key":"next","after":[]}]}).to_string();
        assert!(outline_review_for(&next, &again).unwrap()
            .apply(cwd, &next, &survey, &patch, &Default::default(), None)
            .unwrap_err().contains("还原"));
    }

    #[tokio::test]
    async fn global_patch_preserves_articles_and_rechecks_structure_and_dependencies() {
        let dir = fixture();
        let cwd = dir.path();
        let survey = survey(cwd, "").await.unwrap();
        let mut first = article("open", 0, &["entry", "branch"]);
        first["coverage"]["contrast"] = json!({"condition":"关闭缓存","observe":"读取后端"});
        let draft = json!({"title":"跟踪请求","promise":"跟踪 main 的流程","parts":[
            {"title":"开始","goal":"运行","chapters":[
                {"key":"chapter-1","title":"第一章","goal":"复现","articles":[
                    first,article("next", 8, &["state"]),article("last", 1, &["result"])]}
            ]}
        ]}).to_string();
        let receipt = bind_outline_review(
            r#"{"status":"revise","scope":"all","reason":"调整实验顺序，修订先修关系"}"#,
            &draft,
        ).unwrap();
        let review = outline_review_for(&draft, &receipt).unwrap();
        let apply = |patch: Value| {
            review.apply(cwd, &draft, &survey, &patch.to_string(), &Default::default(), None)
        };
        let original: Outline = decode(&draft).unwrap();
        let updated = apply(json!({"promise":"验证请求如何进入程序","articles":[]})).unwrap();
        assert_eq!(decode::<Outline>(&updated).unwrap().parts, original.parts);
        assert!(revised_articles(&updated).is_none());
        assert!(outline_review_for(&updated, &receipt).is_none());
        assert!(apply(json!({"articles":[]})).is_err());
        assert!(apply(json!({"articles":[{"key":"next","after":["last"]}]})).is_err());
        let mut patch = json!({"articles":[{"key":"next","after":["last"],"write_after":["open"]}],
            "layout":[{"title":"开始","goal":"运行","chapters":[
                {"key":"chapter-1","title":"第一章","goal":"复现","articles":["open","last","next"]}
            ]}]});
        let moved = apply(patch.clone()).unwrap();
        let moved: Outline = decode(&moved).unwrap();
        let articles = &moved.parts[0].chapters[0].articles;
        assert_eq!(articles[1], original.parts[0].chapters[0].articles[2]);
        assert_eq!(articles[2].after, ["last"]);
        assert_eq!(articles[2].writing_dependencies(), ["open"]);
        for invalid in [json!(["open","next"]), json!(["open","next","next"]),
                        json!(["open","last","unknown"])] {
            patch["layout"][0]["chapters"][0]["articles"] = invalid;
            assert!(apply(patch.clone()).unwrap_err().contains("layout"));
        }
        let local = bind_outline_review(
            r#"{"status":"revise","scope":["next"],"reason":"修订说明"}"#,
            &draft,
        ).unwrap();
        let local = outline_review_for(&draft, &local).unwrap();
        assert!(local.apply(cwd, &draft, &survey,
            r#"{"title":"越权修改","articles":[{"key":"next","title":"修改"}]}"#,
            &Default::default(), None).is_err());
    }

    #[tokio::test]
    async fn citation_repair_is_pinned_and_cannot_rewrite_other_fields() {
        let dir = fixture();
        let cwd = dir.path();
        let raw = survey(cwd, "").await.unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let mut first = article("open", 0, &["entry", "branch"]);
        first["coverage"]["contrast"] = json!({"condition":"关闭缓存","observe":"读取后端"});
        let mut wrong = article("next", 8, &["state"]);
        wrong["supporting_sources"] = json!([
            {"path":"f1.rs","symbol":"step1","start":4,"end":5},
            {"path":"f0.rs","symbol":"main","start":1,"end":1}
        ]);
        let last = article("last", 1, &["result"]);
        let draft = json!({"title":"跟踪请求","promise":"跟踪 main 的流程","parts":[
            {"title":"开始","goal":"运行","chapters":[
                {"key":"chapter-1","title":"第一章","goal":"复现","articles":[first,wrong,last]}
            ]}
        ]}).to_string();
        let mut outline: Outline = decode(&draft).unwrap();
        let check = verdict(validate_outline(cwd, &survey, &mut outline, &Default::default()));
        assert!(check.contains("supporting_sources[0]"), "{check}");
        assert!(citation_review(cwd, &draft, &raw, &check.replace("next", "open")).is_none());
        std::fs::write(cwd.join("f1.rs"), "fn uncommitted() {}").unwrap();
        let body = Source {
            path: "f1.rs".into(), symbol: "step1".into(), start: 2, end: 2,
            definition: Some(Definition {start: 1, end: 3}),
        };
        let mut bytes = 1024;
        let header = experiment_header(cwd, &survey.revision, &body, &mut bytes).unwrap();
        assert_eq!(header["code"], json!(["fn step1() {"]));
        assert_eq!(header["source"]["end"], 1);
        assert!(bytes < 1024);
        let mut tiny = 1;
        assert!(experiment_header(cwd, &survey.revision, &body, &mut tiny).is_none());
        assert_eq!(tiny, 1);
        let repair = citation_review(cwd, &draft, &raw, &check).unwrap();
        let inventory = EvidenceInventory::default();
        let prompt = repair.repair_prompt(cwd, &draft, &raw, None, &inventory).unwrap().unwrap();
        assert!(prompt.contains("fn step1()") && !prompt.contains("uncommitted"));
        let apply = |edit: &Value| repair.apply(cwd, &draft, &raw,
            &json!({"articles":[edit]}).to_string(), &inventory, None);
        let mut edit = json!({"key":"next","supporting_sources":[
            {"path":"f1.rs","symbol":"step1","start":1,"end":3},
            {"path":"f0.rs","symbol":"main","start":1,"end":1}
        ]});
        let fixed: Outline = decode(&apply(&edit).unwrap()).unwrap();
        assert_eq!(fixed.parts[0].chapters[0].articles[1].supporting_sources[0].start, 1);
        assert_eq!(fixed.parts[0].chapters[0].articles[0], outline.parts[0].chapters[0].articles[0]);
        edit["title"] = json!("擅自改名");
        assert!(apply(&edit).is_err());
        edit.as_object_mut().unwrap().remove("title");
        edit["supporting_sources"][1]["symbol"] = json!("step1");
        assert!(apply(&edit).is_err());
    }

    #[tokio::test]
    async fn draft_normalization_repairs_missing_keys_and_preserves_cited_calls() {
        let dir = fixture();
        let cwd = dir.path();
        let raw = survey(cwd, "").await.unwrap();
        let mut first = article("open", 0, &["entry", "branch"]);
        first["contrast"] = json!({"condition":"关闭缓存","observe":"读取后端"});
        let mut wrong = article("next", 8, &["state"]);
        wrong["source"]["path"] = json!("f7.rs");
        let mut call = article("last", 1, &["result"]);
        call["source"]["path"] = json!("f0.rs");
        let input = json!({"title":"跟踪请求","promise":"跟踪 main 的流程","parts":[{"title":"开始","goal":"运行","chapters":[
            {"title":"第一章","goal":"复现","articles":[first,wrong]},
            {"key":"chapter-1","title":"第二章","goal":"观察","articles":[call]}
        ]}]});
        let normalize = |text: &str, survey: &str| {
            normalize_outline_draft(cwd, text, survey, &Default::default())
        };
        let draft = normalize(&input.to_string(), &raw);
        assert_eq!(normalize(&draft, &raw), draft);
        let complete = input.to_string();
        for suffix in ["}", "]}"] {
            assert_eq!(normalize(complete.strip_suffix(suffix).unwrap(), &raw), draft);
        }
        let missing_brace = format!("{}]}}]}}]}}", complete.strip_suffix("}]}]}]}").unwrap());
        assert_eq!(normalize(&missing_brace, &raw), draft);
        for broken in [complete.strip_suffix("}]}").unwrap(), r#"{"parts":[{"chapters":[{"title":"cut"#] {
            assert_eq!(normalize(broken, &raw), broken);
        }
        let mut output: Outline = decode(&draft).unwrap();
        let chapters = &output.parts[0].chapters;
        assert_eq!(chapters[0].key, "chapter-2");
        assert_eq!(chapters[1].key, "chapter-1");
        assert!(
            chapters[0].articles[0]
                .coverage
                .as_ref()
                .unwrap()
                .contrast
                .is_some()
        );
        assert_eq!(chapters[0].articles[1].source.path, "f8.rs");
        assert_eq!(chapters[1].articles[0].source.path, "f0.rs");
        let mut s: Survey = decode(&raw).unwrap();
        validate_outline(cwd, &s, &mut output, &Default::default()).unwrap();
        s.files.get_mut("f6.rs").unwrap()["result"]["definitions"] =
            json!([{"path":"f6.rs","symbol":"step8","start":1,"end":3}]);
        let ambiguous: Outline =
            decode(&normalize(&input.to_string(), &compact(&s).unwrap())).unwrap();
        assert_eq!(
            ambiguous.parts[0].chapters[0].articles[1].source.path,
            "f7.rs"
        );
        for bad in [
            "null",
            r#"{"parts":[0]}"#,
            r#"{"parts":[{"chapters":[1]}]}"#,
        ] {
            assert_eq!(normalize(bad, &raw), bad);
        }
    }

    #[tokio::test]
    async fn tracked_markers_cannot_inject_out_of_scope_plans() {
        let dir = fixture();
        let cwd = dir.path();
        for path in [
            "src/jemalloc.c",
            "src/arena.c",
            "include/jemalloc/internal/arena_inlines_b.h",
            "include/jemalloc/jemalloc_defs.h.in",
        ] {
            let file = cwd.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "void example(void) {}").unwrap();
        }
        let source = "void arena_dalloc_no_tcache(void *ptr) {\n if (is_slab(ptr)) {\n  arena_dalloc_small(ptr);\n }\n}";
        std::fs::write(cwd.join("src/arena.c"), source).unwrap();
        git(cwd, &["add", "src", "include"]).unwrap();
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
                "Pin markers",
            ],
        )
        .unwrap();
        std::fs::write(cwd.join("src/arena.c"), "void changed(void) {}").unwrap();
        std::fs::remove_file(cwd.join("src/jemalloc.c")).unwrap();
        let raw = survey(cwd, "paths=src/arena.c -- 只看 arena_dalloc_no_tcache")
            .await.unwrap();
        let s: Survey = decode(&raw).unwrap();
        assert_eq!(s.files.len(), 1);
        let context = &s.files["src/arena.c"]["result"]["definitions"][0]["call_context"];
        assert_eq!(context[1], "2 if (is_slab(ptr)) {");
        let route = s.route.unwrap();
        assert!(route.groups.is_empty() && route.probes.is_empty() && route.checkpoints.is_empty());
    }

    #[test]
    fn branch_context_is_numbered_bounded_and_deduplicated() {
        let caller = Node {
            path: "a.c".into(), name: "release".into(), start: 2, end: 6, calls: vec![],
        };
        let raw = "before\nif (slab) {\n  small();\n} else {\n  large();\n}\nafter";
        let mut budget = 512;
        let lines = call_context(raw, &caller, [3, 5].into_iter(), &mut budget).unwrap();
        assert_eq!(lines, json!(["2 if (slab) {","3 small();","4 } else {","5 large();","6 }"]));
        assert_eq!(512 - budget, compact(&json!({"call_context":lines})).unwrap().len() - 1);
        let mut short = 4;
        assert!(call_context(raw, &caller, [3].into_iter(), &mut short).is_none());
        assert_eq!(short, 4);
    }

    #[test]
    fn legacy_boolean_flags_are_project_independent() {
        let case = LegacyCase {
            condition_any: vec!["trace:true".into()],
            observe_any: vec!["write_log".into()],
            exclude_condition: vec![],
        };
        assert!(!case.matches("未设置 ENGINE_OPTIONS=trace:true", "write_log"));
        assert!(!case.matches("retrace:true 或 trace:true_extra", "write_log"));
        assert!(case.matches("不使用 trace:true，随后设置 APP=trace:true", "write_log"));
    }

    #[test]
    fn legacy_checkpoint_keeps_negated_cache_settings() {
        let group: Group = serde_json::from_value(json!({
            "terms":[],"edges":[],"cases":[
                {"condition_any":["清空"],"exclude_condition":["tcache:false"],"observe_any":["arena_cache_bin_fill_small"]},
                {"condition_any":["tcache:false"],"observe_any":["arena_malloc_small"]}
            ]
        })).unwrap();
        let mut a = article("check", 1, &["branch"]);
        a["coverage"]["condition"] = json!("先清空线程缓存再申请");
        a["coverage"]["observe"] = json!("进入 arena_malloc_small");
        a["coverage"]["contrast"] = json!({"condition":"设置 MALLOC_CONF=tcache:false 后启动","observe":"进入 arena_cache_bin_fill_small"});
        let matches = |a: &Value| {
            group
                .check_contrast(&serde_json::from_value(a.clone()).unwrap())
                .is_ok()
        };
        assert!(!matches(&a));
        a["coverage"]["observe"] = json!("进入 arena_cache_bin_fill_small");
        a["coverage"]["contrast"]["observe"] = json!("进入 arena_malloc_small");
        assert!(matches(&a));
        for condition in [
            "默认配置（非 tcache:false），清空缓存",
            "清空缓存，不设 tcache:false",
            "未设置 MALLOC_CONF=tcache:false，清空缓存",
        ] {
            a["coverage"]["condition"] = json!(condition);
            assert!(matches(&a), "{condition}");
        }
        a["coverage"]["contrast"]["condition"] = json!("不设 tcache:false");
        assert!(!matches(&a));
        a["coverage"]["contrast"]["condition"] = json!("设置 MALLOC_CONF=tcache:false 后启动");
        a["coverage"]["condition"] = json!("先不设 tcache:false，再设置 tcache:false 并清空缓存");
        assert!(!matches(&a));
        a["coverage"]["condition"] = json!("设置 tcache:false 并清空线程缓存");
        assert!(!matches(&a));
    }

    #[test]
    fn large_call_repair_keeps_shared_owners_and_sibling_edges_together() {
        let mut gaps = Gaps::default();
        for (from, to) in [("step1","a"), ("step2","b"), ("step3","c"),
                           ("step4","d"), ("step1","e"), ("step5","f")] {
            gaps.missing.insert(from.into());
            gaps.issues.insert(Gap::Call(from.into(), to.into()));
            gaps.call_messages.push((from.into(), gaps.messages.len()));
            gaps.messages.push(format!("{from} -> {to}"));
        }
        let mut a: Article = serde_json::from_value(article("first", 1, &["state"])).unwrap();
        let b: Article = serde_json::from_value(article("other", 5, &["state"])).unwrap();
        a.supporting_sources.push(serde_json::from_value(article("aux", 4, &[])["source"].clone()).unwrap());
        gaps.allow_source_edit(&a);
        gaps.allow_source_edit(&b);
        let batch = gaps.call_batch(&[&a, &b]).unwrap();
        assert_eq!(batch.messages, ["step1 -> a","step2 -> b","step4 -> d","step1 -> e"]);
        assert_eq!(batch.edits, BTreeSet::from(["first".into()]));
        assert_eq!(gaps.issues.len(), 6);
        gaps.issues.insert(Gap::EntryStage);
        assert!(gaps.call_batch(&[&a, &b]).is_none());
    }

    #[tokio::test]
    async fn callback_definition_must_be_named_and_passed_by_address() {
        let dir = fixture();
        let cwd = dir.path();
        std::fs::write(cwd.join("a.c"),"void fallback(void) {}\nvoid other(void) {}\nvoid run(void) { dispatch(arg, &fallback); }").unwrap();
        git(cwd, &["add", "a.c"]).unwrap();
        git(
            cwd,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-qm",
                "Callback",
            ],
        )
        .unwrap();
        let mut survey: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        survey.files.insert(
            "a.c".into(),
            json!({"result":{"definitions":[
                {"path":"a.c","symbol":"fallback","start":1,"end":1},
                {"path":"a.c","symbol":"other","start":2,"end":2}
            ]}}),
        );
        let mut a: Article = serde_json::from_value(article("first", 1, &["entry"])).unwrap();
        a.source = Source {
            symbol: "run".into(),
            path: "a.c".into(),
            start: 3,
            end: 3,
            definition: None,
        };
        assert!(requested_callback(cwd, &survey, &a, "other").is_none());
        let source = requested_callback(cwd, &survey, &a, "核对 fallback 定义").unwrap();
        assert_eq!((source.start, source.end), (1, 1));
        a.supporting_sources.push(source);
        assert!(requested_callback(cwd, &survey, &a, "fallback").is_none());
    }

    #[tokio::test]
    async fn observed_call_moves_once_only_when_the_pinned_window_is_unique() {
        let dir = fixture();
        let cwd = dir.path();
        let mut survey: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let setup = |id: &str, executed: bool| {
            json!({"case_id":id, "action":"执行操作",
            "expected":{"symbol":"step2","executed":executed},
            "fixed":{"startup":id,"observe":format!("检查调用 {id}")}})
        };
        survey.route.as_mut().unwrap().groups = serde_json::from_value(json!([{
            "terms":["main"],"compare":"step1","edges":[["step1","step2"]],
            "cases":[setup("hit",true),setup("miss",false)]
        }]))
        .unwrap();
        let mut a: Article = serde_json::from_value(article("first", 1, &["branch"])).unwrap();
        let mut pair = survey
            .route
            .as_ref()
            .unwrap()
            .fixed_batch_pair(&a, "main")
            .unwrap();
        pair["stages"] = json!(["branch"]);
        let pair: Coverage = serde_json::from_value(pair).unwrap();
        let call = Source {
            start: 2,
            end: 2,
            ..a.source.clone()
        };
        a.supporting_sources = vec![call.clone(), call.clone()];
        assert!(!focus_observed_call(cwd, &survey, &mut a, &pair));
        a.supporting_sources.pop();
        a.coverage = Some(pair.clone());
        let mut kept = Vec::new();
        retain_comparison_calls(&survey, &a, &a.source, &mut kept);
        assert_eq!(kept, vec![call.clone()]);
        retain_comparison_calls(&survey, &a, &a.source, &mut kept);
        assert_eq!(kept, vec![call.clone()]);
        let mut redundant = Vec::new();
        retain_comparison_calls(&survey, &a, &call, &mut redundant);
        assert!(redundant.is_empty());
        let mut mismatch = pair.clone();
        mismatch.expected.as_mut().unwrap().symbol = "other".into();
        assert!(!focus_observed_call(cwd, &survey, &mut a, &mismatch));
        assert!(focus_observed_call(cwd, &survey, &mut a, &pair));
        assert_eq!(a.source, call);
        assert_eq!(a.supporting_sources[0].start, 1);
        assert!(!focus_observed_call(cwd, &survey, &mut a, &pair));
    }

    #[tokio::test]
    async fn projected_experiment_requires_one_owner_and_a_pinned_call() {
        let dir = fixture();
        let mut survey: Survey = decode(&survey(dir.path(), "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let route = Route {
            probes: profile.probes,
            groups: profile.groups,
            ..Default::default()
        };
        survey.files.insert("arena.c".into(), json!({"result":{"definitions":[
            {"symbol":"arena_malloc","calls":[[335,"tcache_alloc_small"],[368,"arena_malloc_hard"]]},
            {"symbol":"arena_malloc_small","calls":[[1891,"arena_bin_malloc_no_fresh_slab"]]}
        ]}}));
        let mut owner = article("owner", 1, &["branch"]);
        owner["source"] = json!({"path":"arena.c","symbol":"arena_malloc","start":335,"end":335});
        let mut probe = article("probe", 2, &["state"]);
        probe["source"] =
            json!({"path":"arena.c","symbol":"arena_malloc_small","start":1891,"end":1891});
        let mut book: Outline = serde_json::from_value(json!({"title":"小对象 malloc","promise":"跟踪分配",
            "parts":[{"title":"开始","goal":"错误承诺","chapters":[{"key":"cases","title":"第一章","goal":"错误承诺","articles":[owner,probe]}]}]})).unwrap();
        let labels = BTreeMap::from([
            ("owner".into(), vec!["branch".into()]),
            ("probe".into(), vec!["state".into()]),
        ]);
        let owners = route.allocate_pairs(&survey, &book, &labels).unwrap();
        let mut fixed = BTreeMap::new();
        route.project_probes(dir.path(), &survey, &mut book, &labels, &mut fixed);
        assert!(fixed.is_empty());
        let mut fixed = owners.clone();
        route.project_probes(dir.path(), &survey, &mut book, &labels, &mut fixed);
        assert_eq!(
            fixed["probe"].condition,
            fixed["owner"].contrast.as_ref().unwrap().condition
        );
        assert!(fixed["probe"].condition.contains("tcache:false"));
        assert_eq!(
            book.parts[0].chapters[0].articles[0].title,
            "arena_malloc 的分支条件与路径对照"
        );
        assert_eq!(
            book.parts[0].chapters[0].articles[1].title,
            "arena_malloc_small 的持锁分配入口"
        );
        assert!(fixed["probe"].observe.contains("首次调用 arena_bin_malloc_no_fresh_slab"));
        book.parts[0].chapters[0].articles[0].coverage = Some(fixed["owner"].clone());
        book.parts[0].chapters[0].articles[1].coverage = Some(fixed["probe"].clone());
        let probe = &book.parts[0].chapters[0].articles[1];
        assert_eq!(route.setup_owner(&book, probe), Some("owner"));
        let mut ambiguous: Outline = serde_json::from_value(json!(book)).unwrap();
        let mut duplicate = ambiguous.parts[0].chapters[0].articles[0].clone();
        duplicate.key = "duplicate".into();
        ambiguous.parts[0].chapters[0].articles.push(duplicate);
        assert!(route.setup_owner(&ambiguous, probe).is_none());
        route.sync_goals(&mut book);
        assert!(book.parts[0].chapters[0].goal.contains("arena_malloc"));
        assert!(!book.parts[0].goal.contains("错误承诺"));
        let mut guarded: Outline = serde_json::from_value(json!(book)).unwrap();
        let a = &mut guarded.parts[0].chapters[0].articles[1];
        a.source = serde_json::from_value(
            json!({"path":"bin.h","symbol":"tcache_alloc_small","start":156,"end":179}),
        )
        .unwrap();
        survey.files.insert("bin.h".into(),json!({"result":{"definitions":[{
            "symbol":"tcache_alloc_small","calls":[[136,"cache_bin_alloc"],[167,"tcache_alloc_small_hard"]]
        }]}}));
        let mut bound = owners.clone();
        route.project_probes(dir.path(), &survey, &mut guarded, &labels, &mut bound);
        let a = &mut guarded.parts[0].chapters[0].articles[1];
        assert_eq!(
            (a.supporting_sources[0].start, a.supporting_sources[0].end),
            (136, 155)
        );
        a.coverage = Some(bound["probe"].clone());
        assert!(route.shared_setup(a));
        a.coverage.as_mut().unwrap().condition = "独立实验".into();
        assert!(!route.shared_setup(a));
        a.supporting_sources.clear();
        survey.files.get_mut("bin.h").unwrap()["result"]["definitions"][0]["calls"][0][0] =
            json!(100);
        let mut bound = owners.clone();
        route.project_probes(dir.path(), &survey, &mut guarded, &labels, &mut bound);
        assert_eq!(bound, owners);
        let mut fixed = owners.clone();
        book.parts[0].chapters[0].articles[1].source.start = 1892;
        book.parts[0].chapters[0].articles[1].source.end = 1892;
        route.project_probes(dir.path(), &survey, &mut book, &labels, &mut fixed);
        assert_eq!(fixed, owners);
        book.parts[0].chapters[0].articles[1].source.start = 1891;
        survey.files.insert(
            "other.c".into(),
            json!({"result":{"definitions":[{"symbol":"arena_malloc_small","calls":[]}]}}),
        );
        route.project_probes(dir.path(), &survey, &mut book, &labels, &mut fixed);
        assert_eq!(fixed, owners);
    }

    #[tokio::test]
    async fn fixed_owners_are_resolved_across_batches_before_dispatch() {
        let dir = fixture();
        let mut survey: Survey = decode(&survey(dir.path(), "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        survey.route.as_mut().unwrap().groups = profile.groups;
        survey.files.insert("arena.h".into(), json!({"result":{"definitions":[{
            "symbol":"arena_malloc","calls":[[335,"tcache_alloc_small"],[368,"arena_malloc_hard"]]
        }]}}));
        let source = |line: usize| json!({
            "path":"arena.h","symbol":"arena_malloc","start":line,"end":line
        });
        let mut rows: Vec<_> = (0..6).map(|i| article(&format!("page{i}"), i, &["branch"])).collect();
        rows[0]["supporting_sources"] = json!([source(335)]);
        rows[1]["supporting_sources"] = json!([source(345)]);
        rows[4]["source"] = source(335);
        rows[5]["source"] = source(368);
        let mut outline: Outline = serde_json::from_value(json!({"title":"跟踪请求","promise":"跟踪分配",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"cases","title":"第一章","goal":"复现","articles":rows}]}]})).unwrap();
        let stages = outline_articles(&outline)
            .map(|a| (a.key.clone(), vec!["branch".to_owned()])).collect();
        let route = survey.route.as_ref().unwrap();
        let allocate = |o: &Outline| route.allocate_pairs(&survey, o, &stages).unwrap();
        let owners = allocate(&outline);
        assert_eq!(owners.keys().map(String::as_str).collect::<Vec<_>>(), ["page4", "page5"]);
        let incidental = outline_articles(&outline).next().unwrap();
        assert!(route.writer_cases(incidental).is_none());
        assert!(route.review_cases(incidental).is_some());
        outline.parts[0].chapters[0].articles.reverse();
        assert_eq!(allocate(&outline), owners);
        // A proven supporting call can still own the pair without a primary.
        outline.parts[0].chapters[0].articles.retain(|a| a.key != "page4");
        let fallback = allocate(&outline);
        assert!(fallback.contains_key("page0"));
        assert!(!fallback.contains_key("page1"));
        assert_eq!(fallback.len(), 2);
    }

    #[tokio::test]
    async fn fixed_pair_can_cover_disjoint_calls_but_not_repeat_a_branch() {
        let dir = fixture();
        let mut s: Survey = decode(&survey(dir.path(), "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let route = s.route.as_mut().unwrap();
        route.groups = profile.groups;
        s.files.insert("arena.h".into(), json!({"result":{"definitions":[{
            "symbol":"arena_malloc","calls":[[335,"tcache_alloc_small"],[368,"arena_malloc_hard"],[344,"irrelevant"]]
        }]}}));
        let branch = |key: &str, line: usize, first: &str, second: &str| {
            let mut a = article(key, 0, &["branch"]);
            a["source"] = json!({"path":"arena.h","symbol":"arena_malloc","start":line,"end":line});
            a["coverage"] =
                json!({"stages":["branch"],"case_id":first,"contrast":{"case_id":second}});
            route.expand_draft_experiment(&mut a);
            a
        };
        let a = branch("refill", 335, "cache_refill", "cache_bypass");
        let b = branch("bypass", 368, "cache_bypass", "cache_refill");
        let mut outline: Outline = serde_json::from_value(json!({"title":"跟踪请求","promise":"跟踪分配",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"cases","title":"第一章","goal":"复现","articles":[a,b]}]}]})).unwrap();
        validate_experiments(None, &outline, true, Some(&s)).unwrap();
        assert!(validate_experiments(None, &outline, true, None).is_err());
        // A missing second branch should grant citation edits only if the
        // fixed comparison would overlap the first one's target.
        s.topic = "检查分流".into();
        let groups = &mut s.route.as_mut().unwrap().groups;
        groups.retain(|g| g.compare.as_deref() == Some("arena_malloc"));
        groups[0].requires = None;
        groups[0].terms = vec!["分流".into()];
        groups[0]
            .edges
            .retain(|[caller, _]| caller == "arena_malloc");
        let mut primary: Outline = serde_json::from_value(json!(&outline)).unwrap();
        primary.parts[0].chapters[0].articles[1].coverage =
            serde_json::from_value(article("intro", 0, &["entry"])["coverage"].clone()).unwrap();
        attach_named_calls(&mut primary, &s);
        assert!(gaps(&s, &primary).unwrap().issues.is_empty());
        assert_eq!(primary.parts[0].chapters[0].articles[0].supporting_sources[0].start, 368);
        let pair = s.route.as_ref().unwrap().fixed_batch_pair(&primary.parts[0].chapters[0].articles[0], "").unwrap();
        assert_eq!(pair["case_id"], "cache_refill");
        assert_eq!(pair["contrast"]["case_id"], "cache_bypass");
        let mut shared: Outline = serde_json::from_value(json!(&outline)).unwrap();
        let other = &mut shared.parts[0].chapters[0].articles[1];
        other.supporting_sources.push(other.source.clone());
        other.source.symbol = "main".into();
        other.coverage = serde_json::from_value(article("intro", 0, &["entry"])["coverage"].clone()).unwrap();
        attach_named_calls(&mut shared, &s);
        attach_named_calls(&mut shared, &s);
        let copied = &shared.parts[0].chapters[0].articles[0].supporting_sources;
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].start, 368);
        assert!(gaps(&s, &shared).unwrap().issues.is_empty());
        attach_named_calls(&mut outline, &s);
        assert!(outline_articles(&outline).all(|a| a.supporting_sources.is_empty()));
        let before = outline.parts[0].chapters[0].articles[1].coverage.take();
        assert!(gaps(&s, &outline).unwrap().coverage_only("bypass"));
        let overlap = outline.parts[0].chapters[0].articles[0].source.clone();
        outline.parts[0].chapters[0].articles[1]
            .supporting_sources
            .push(overlap);
        let report = gaps(&s, &outline).unwrap();
        assert!(!report.coverage_only("bypass"));
        assert!(!report.edits.contains("refill"));
        let second = &mut outline.parts[0].chapters[0].articles[1];
        second.supporting_sources.clear();
        second.coverage = before;
        assert!(gaps(&s, &outline).unwrap().issues.is_empty());
        for (start, end) in [(333, 337), (344, 344), (370, 371)] {
            let src = &mut outline.parts[0].chapters[0].articles[1].source;
            src.start = start;
            src.end = end;
            assert!(validate_experiments(None, &outline, true, Some(&s))
                .unwrap_err()
                .contains("重复"));
        }
    }

    #[tokio::test]
    async fn coverage_patch_expands_fixed_pair_against_the_edited_article() {
        let dir = fixture();
        let mut s: Survey = decode(&survey(dir.path(), "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let route = s.route.as_mut().unwrap();
        route.groups = profile.groups;
        let mut entry: Article = serde_json::from_value(article("open", 0, &["entry"])).unwrap();
        let mut patch = json!({"stages":["entry","branch"],"case_id":"warm_cache_hit",
            "contrast":{"case_id":"empty_cache_miss","condition":"清空缓存","observe":"未命中"}});
        let original = entry.coverage.clone();
        let uncited = entry.merge_coverage(patch.clone(), Some(route)).unwrap();
        assert!(uncited.expected.is_none());
        entry.supporting_sources.push(serde_json::from_value(json!({
            "path":"cache.h","symbol":"imalloc_fastpath","start":1,"end":2
        })).unwrap());
        let fixed = entry.merge_coverage(patch.clone(), Some(route)).unwrap();
        assert!(fixed.expected.as_ref().unwrap().executed);
        assert!(!fixed.contrast.as_ref().unwrap().expected.as_ref().unwrap().executed);
        assert_eq!(entry.coverage, original);
        patch["contrast"]["expected"] = json!({"symbol":"fastpath_success_finish","executed":true});
        entry.coverage = Some(entry.merge_coverage(patch.clone(), Some(route)).unwrap());
        let group = route.experiment_groups(&entry)[0];
        let error = group.check_contrast(&entry).unwrap_err().unwrap();
        assert_eq!(error["code"], "EXECUTION_MISMATCH");
        patch["contrast"]["expected"] = Value::Null;
        entry.coverage = Some(entry.merge_coverage(patch.clone(), Some(route)).unwrap());
        let error = group.check_contrast(&entry).unwrap_err().unwrap();
        assert_eq!(error["code"], "MISSING_EXPECTED");
        patch["contrast"]["unexpected"] = json!(true);
        assert!(entry.merge_coverage(patch, Some(route)).is_err());
    }

    #[tokio::test]
    async fn review_blocks_fixed_recipe_edits_and_recovers_legacy_findings() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        s.route.as_mut().unwrap().groups = profile.groups;
        let survey_text = compact(&s).unwrap();
        let mut a = article("cache", 0, &["entry", "branch"]);
        a["supporting_sources"] =
            json!([{"path":"cache.h","symbol":"imalloc_fastpath","start":1,"end":2}]);
        a["coverage"] = json!({"stages":["entry","branch"],"case_id":"empty_cache_miss",
            "contrast":{"case_id":"warm_cache_hit"}});
        let input = json!({"title":"跟踪请求","promise":"跟踪分配","parts":[{"title":"开始","goal":"运行",
            "chapters":[{"title":"第一章","goal":"复现","articles":[a,article("free",1,&["state"]),article("stable",2,&["state"])]}]}]});
        let draft = normalize_outline_draft(cwd, &input.to_string(), &survey_text, &Default::default());
        let mut round = ReviewRound::for_survey(&draft, None, Some(&survey_text)).unwrap();
        let mut revise = json!({"status":"revise","reason":"修订实验","scope":["cache","free"],"approved_articles":["stable"],
            "issues":[{"target":"articles.cache.coverage.contrast.observe","requirement":"说明命中"},
                {"target":"articles.free.coverage.condition","requirement":"明确前提"}]});
        let mut group = revise.clone();
        group["issues"][0]["target"] = json!("articles.cache.coverage.contrast");
        let raw = group.to_string();
        let mut grouped = ReviewRound::for_survey(&draft, None, Some(&survey_text)).unwrap();
        assert!(grouped.bind(&raw, &draft).unwrap_err().contains("固定实验"));
        assert!(ReviewRepair::new(&grouped, &raw, &draft).is_none());
        assert!(grouped.prepare_correction(&raw, &draft).contains("明确前提"));
        assert!(round.bind(&revise.to_string(), &draft).unwrap_err().contains("固定实验"));
        for id in ["empty_cache_miss", "warm_cache_hit", "unknown"] {
            let mut alias = revise.clone();
            alias["issues"][0]["target"] =
                json!(format!("articles.cache.experiment_cases#{id}.condition"));
            let error = round.bind(&alias.to_string(), &draft).unwrap_err();
            assert_eq!(error.contains("固定实验"), id != "unknown", "{error}");
        }
        let legacy = ReviewRound::new(&draft, None).unwrap().bind(&revise.to_string(), &draft).unwrap();
        assert!(round.conflicts(&outline_review_for(&draft, &legacy).unwrap()));
        let resumed = ReviewRound::for_survey(&draft, Some(&legacy), Some(&survey_text)).unwrap();
        assert_eq!(resumed.targets, ["cache", "free"]);
        assert!(round.prepare_correction(&revise.to_string(), &draft).contains("明确前提"));
        assert_eq!(round.targets, ["cache", "free", "stable"]);
        let pass = json!({"status":"pass","reason":"已核对","approved_articles":["cache","free"]});
        assert!(resumed.bind(&pass.to_string(), &draft).is_err());
        revise["scope"] = json!(["free"]);
        revise["issues"].as_array_mut().unwrap().remove(0);
        revise["approved_articles"] = json!(["cache"]);
        let bound = resumed.bind(&revise.to_string(), &draft).unwrap();
        assert!(outline_review_for(&draft, &bound).unwrap().replaces_invalid);
        assert_eq!(outline_review_for(&draft, &bound).unwrap().issues.len(), 1);
        // Corrections need not echo the original text. The effective
        // receipt still has to cover the retained issue in its scope.
        revise["issues"] = json!([]);
        for review in [&resumed, &round] {
            let bound = review.bind(&revise.to_string(), &draft).unwrap();
            let receipt = outline_review_for(&draft, &bound).unwrap();
            assert_eq!(receipt.issues.len(), 1);
            assert_eq!(receipt.issues[0].requirement, "明确前提");
        }
        revise["scope"] = json!(["cache"]);
        revise["approved_articles"] = json!(["free"]);
        revise["issues"] = json!([{"target":"articles.cache.question","requirement":"说明命中"}]);
        assert!(round.bind(&revise.to_string(), &draft).is_err());
        assert!(resumed.bind(&revise.to_string(), &draft).is_err());
    }

    #[tokio::test]
    async fn compact_draft_expands_only_the_cited_fixed_pair_before_review() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let route = s.route.as_mut().unwrap();
        route.groups = profile.groups;
        let survey_text = compact(&s).unwrap();
        let mut a = article("cache", 0, &["entry", "branch"]);
        a["supporting_sources"] =
            json!([{"path":"cache.h","symbol":"imalloc_fastpath","start":1,"end":2}]);
        a["coverage"] = json!({"stages":["entry","branch"],"case_id":"empty_cache_miss",
            "contrast":{"case_id":"warm_cache_hit"}});
        let expand = |a: &Value| {
            let input = json!({"title":"跟踪请求","promise":"跟踪分配","parts":[{"title":"开始","goal":"运行",
                "chapters":[{"title":"第一章","goal":"复现","articles":[a]}]}]});
            let draft =
                normalize_outline_draft(cwd, &input.to_string(), &survey_text, &Default::default());
            decode::<Outline>(&draft)
        };
        let mut malformed = article("bad", 1, &["state"]);
        malformed["coverage"] = json!({"stages":["state"],"condition_any":["命中缓存"]});
        let mixed = json!({"title":"跟踪请求","promise":"跟踪分配","parts":[{"title":"开始","goal":"运行",
            "chapters":[{"title":"第一章","goal":"复现","articles":[a,malformed]}]}]});
        let normalized = normalize_outline_draft(
            cwd, &mixed.to_string(), &survey_text, &Default::default(),
        );
        let error = decode::<Outline>(&normalized).unwrap_err();
        assert!(error.contains("articles[1]") && error.contains("condition_any"), "{error}");
        let draft = expand(&a).unwrap();
        let full = &draft.parts[0].chapters[0].articles[0];
        let group = s.route.as_ref().unwrap().experiment_groups(full)[0];
        group.check_contrast(full).unwrap();
        let c = full.coverage.as_ref().unwrap();
        assert!(!c.expected.as_ref().unwrap().executed);
        assert!(
            c.contrast
                .as_ref()
                .unwrap()
                .expected
                .as_ref()
                .unwrap()
                .executed
        );
        assert!(c.condition.contains("thread.tcache.flush"));
        assert!(decode::<Article>(&a.to_string()).is_err());
        let mut wrong = a.clone();
        wrong["coverage"]["expected"] = json!({"symbol":"fastpath_success_finish","executed":true});
        let bad = expand(&wrong).unwrap();
        let error = group
            .check_contrast(&bad.parts[0].chapters[0].articles[0])
            .unwrap_err()
            .unwrap();
        assert_eq!(error["code"], "EXECUTION_MISMATCH");
        wrong["coverage"]["expected"] = Value::Null;
        let bad = expand(&wrong).unwrap();
        assert_eq!(
            group
                .check_contrast(&bad.parts[0].chapters[0].articles[0])
                .unwrap_err()
                .unwrap()["code"],
            "MISSING_EXPECTED"
        );
        for id in ["unknown", "empty_cache_miss", "uncached_free"] {
            let mut bad = a.clone();
            bad["coverage"]["contrast"]["case_id"] = json!(id);
            assert!(expand(&bad).is_err());
        }
        a["supporting_sources"] = json!([]);
        let error = expand(&a).unwrap_err();
        let uncited = json!({"parts":[{"chapters":[{"articles":[a]}]}]});
        let hint = s.route.as_ref().unwrap().explain_missing_fields(&uncited.to_string(), error);
        assert!(hint.contains("文章 cache 的固定实验缺少 imalloc_fastpath"), "{hint}");
    }

    #[test]
    fn experiment_binding_never_splices_cited_pairs_or_chooses_by_order() {
        let case = |id: &str, action: &str, executed: bool| json!({
            "case_id":id,"action":action,"expected":{"symbol":"emit","executed":executed},
            "fixed":{"startup":"demo","observe":action}
        });
        let group = |name: &str, first: &str, second: &str| json!({
            "compare":name,"terms":[name],"edges":[[name,"emit"]],
            "cases":[case(first, name, true),case(second, name, false)]
        });
        let mut route = Route {
            groups: serde_json::from_value(json!([
                group("step1","on","off"), group("helper","on","skip")
            ])).unwrap(),
            ..Default::default()
        };
        let build = |first: &str, second: &str| {
            let mut raw = article("branch", 1, &["branch"]);
            raw["supporting_sources"] = json!([{"path":"helper.rs","symbol":"helper","start":1,"end":2}]);
            raw["coverage"] = json!({"stages":["branch"],"case_id":first,
                "expected":{"symbol":"emit","executed":true},"condition":"original","observe":"primary",
                "contrast":{"case_id":second,"expected":{"symbol":"emit","executed":false},
                "condition":"other","observe":"secondary"}});
            serde_json::from_value::<Article>(raw).unwrap()
        };
        let original = build("on","off");
        for _ in 0..2 {
            let mut bound = original.clone();
            route.bind_experiment(&mut bound);
            let coverage = bound.coverage.as_ref().unwrap();
            assert_eq!(coverage.observe, "step1");
            assert_eq!(coverage.contrast.as_ref().unwrap().observe, "step1");
            assert_eq!(route.review_cases(&bound).unwrap().as_array().unwrap().len(), 1);
            route.selected_pair(&bound).unwrap().group.check_contrast(&bound).unwrap();
            route.groups.reverse();
        }
        let unchanged = |route: &Route, mut candidate: Article| {
            let before = candidate.clone();
            route.bind_experiment(&mut candidate);
            assert_eq!(candidate, before);
            assert!(route.fixed_experiments(&candidate).iter().all(Option::is_none));
        };
        let mut wrong = original.clone();
        wrong.coverage.as_mut().unwrap().expected.as_mut().unwrap().executed = false;
        unchanged(&route, wrong);
        unchanged(&route, build("on","on"));
        route.groups[1] = serde_json::from_value(group("helper","other","skip")).unwrap();
        unchanged(&route, build("on","skip"));
        route.groups[1] = serde_json::from_value(group("helper","on","off")).unwrap();
        unchanged(&route, original.clone());
        assert!(route.fixed_batch_pair(&original, "step1").is_none());
        let mut compact = json!(original);
        compact["coverage"].as_object_mut().unwrap().remove("observe");
        route.expand_draft_experiment(&mut compact);
        assert!(compact["coverage"].get("observe").is_none());
    }

    #[test]
    fn structured_cases_match_both_orders_and_report_the_exact_field() {
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let mut count = 0;
        let route = Route {
            groups: profile.groups,
            ..Default::default()
        };
        for group in &route.groups {
            let Some(Cases::Structured([a, b])) = &group.cases else {
                continue;
            };
            count += 1;
            for (first, second) in [(a, b), (b, a)] {
                let mut raw = article("experiment", 1, &["branch"]);
                raw["source"]["symbol"] = json!(group.compare);
                let c = &mut raw["coverage"];
                c["case_id"] = json!(first.case_id);
                c["expected"] = json!(first.expected);
                c["condition"] = json!("采用指定配置复现操作（未设置其他选项）");
                c["contrast"] = json!({"condition":"按对照条件再运行一次","observe":"记录对照状态",
                    "case_id":second.case_id,"expected":second.expected});
                let check = |raw: &Value| {
                    group.check_contrast(&serde_json::from_value(raw.clone()).unwrap())
                };
                let mut bound: Article = serde_json::from_value(raw).unwrap();
                route.bind_experiment(&mut bound);
                let raw = json!(bound);
                for (side, case) in [
                    (&raw["coverage"], first),
                    (&raw["coverage"]["contrast"], second),
                ] {
                    let fixed = case.fixed.as_ref().unwrap();
                    let condition = side["condition"].as_str().unwrap();
                    assert!(condition.contains(&fixed.startup));
                    assert!(condition.contains(&case.action));
                    assert_eq!(side["observe"], fixed.observe);
                }
                check(&raw).unwrap();
                for (path, wrong, code) in [
                    (
                        "condition",
                        json!("忽略启动配置"),
                        "FIXED_EXPERIMENT_MISMATCH",
                    ),
                    (
                        "contrast/observe",
                        json!("误报命中"),
                        "FIXED_EXPERIMENT_MISMATCH",
                    ),
                    ("case_id", json!("unknown"), "CASE_MISMATCH"),
                    ("contrast/case_id", json!(first.case_id), "CASE_MISMATCH"),
                    ("expected", Value::Null, "MISSING_EXPECTED"),
                    ("expected/symbol", json!("wrong"), "SYMBOL_MISMATCH"),
                    (
                        "contrast/expected/executed",
                        json!(!second.expected.executed),
                        "EXECUTION_MISMATCH",
                    ),
                ] {
                    let mut bad = raw.clone();
                    *bad.pointer_mut(&format!("/coverage/{path}")).unwrap() = wrong.clone();
                    let issue = check(&bad).unwrap_err().unwrap();
                    assert_eq!(issue["article"], "experiment");
                    assert_eq!(
                        issue["field"],
                        format!("coverage.{}", path.replace('/', "."))
                    );
                    assert_eq!(issue["code"], code);
                    assert_eq!(issue["actual"], wrong);
                    assert_eq!(issue["retryable"], true);
                }
            }
        }
        assert_eq!(count, 5);
    }

    #[test]
    fn only_saved_fixed_experiments_block_stale_approvals() {
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let group = profile
            .groups
            .into_iter()
            .find(|g| g.compare.as_deref() == Some("pac_decay_stashed"))
            .unwrap();
        let mut saved = json!(Route {
            groups: vec![group],
            ..Default::default()
        });
        let mut raw = article("decay", 1, &["branch"]);
        raw["source"]["symbol"] = json!("pac_decay_stashed");
        let pinned = saved.clone();
        let cases = saved["groups"][0]["cases"].as_array_mut().unwrap();
        for case in cases.iter_mut() {
            case.as_object_mut().unwrap().remove("fixed");
            case["action"] = json!("按原配置执行");
        }
        let c = &mut raw["coverage"];
        c["condition"] = json!("保持默认 dirty 与 muzzy 配置");
        c["case_id"] = cases[0]["case_id"].clone();
        c["expected"] = cases[0]["expected"].clone();
        c["contrast"] = json!({"condition":"设置 MALLOC_CONF=muzzy:0","observe":"直接归还系统",
            "case_id":cases[1]["case_id"],"expected":cases[1]["expected"]});
        let restored: Route = serde_json::from_value(saved).unwrap();
        assert!(!restored.groups[0].has_fixed_pair());
        let route: Route = serde_json::from_value(pinned).unwrap();
        let group = &route.groups[0];
        let mut a: Article = serde_json::from_value(raw).unwrap();
        let issue = group.check_contrast(&a).unwrap_err().unwrap();
        assert_eq!(issue["code"], "FIXED_EXPERIMENT_MISMATCH");
        assert_eq!(issue["field"], "coverage.condition");
        assert!(issue["expected"]
            .as_str()
            .unwrap()
            .contains("muzzy_decay_ms:-1"));
        route.bind_experiment(&mut a);
        group.check_contrast(&a).unwrap();
        let other = a.coverage.as_mut().unwrap().contrast.as_mut().unwrap();
        assert!(other.condition.contains("muzzy_decay_ms:0"));
        assert!(!other.condition.contains("muzzy:0"));
        other.observe = "直接归还系统".into();
        let issue = group.check_contrast(&a).unwrap_err().unwrap();
        assert_eq!(issue["field"], "coverage.contrast.observe");
        route.bind_experiment(&mut a);
        let mut a = json!(a);
        let c = &mut a["coverage"];
        for field in ["condition", "observe", "case_id", "expected"] {
            let other = c["contrast"][field].take();
            c["contrast"][field] = c[field].take();
            c[field] = other;
        }
        group
            .check_contrast(&serde_json::from_value(a).unwrap())
            .unwrap();
    }

    #[tokio::test]
    async fn wrong_execution_flag_is_locally_repairable_without_changing_prose() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups.push(serde_json::from_value(json!({
            "terms":["main"],"compare":"main","edges":[["main","step1"]],
            "cases":[
                {"case_id":"enabled","action":"开启","expected":{"symbol":"step1","executed":true}},
                {"case_id":"disabled","action":"关闭","expected":{"symbol":"step1","executed":false}}
            ]
        })).unwrap());
        let raw = compact(&s).unwrap();
        let mut open = article("open", 0, &["entry", "branch"]);
        open["coverage"]["case_id"] = json!("enabled");
        open["coverage"]["expected"] = json!({"symbol":"step1","executed":true});
        open["coverage"]["contrast"] = json!({"condition":"关闭开关后重试","observe":"断点未触发",
            "case_id":"disabled","expected":{"symbol":"step1","executed":true}});
        let draft=json!({"title":"跟踪请求","promise":"跟踪 main 的流程","parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现","articles":[open,article("finish",9,&["state","result"])]}]}]}).to_string();
        let status = verdict(check(&s, &decode(&draft).unwrap()));
        assert!(status.contains("剩余缺口数 1"));
        assert_eq!(status.matches("EXECUTION_MISMATCH").count(), 1);
        let review = gap_review(&draft, &raw, &status).unwrap();
        let inventory = Default::default();
        let prompt = review
            .repair_prompt(cwd, &draft, &raw, None, &inventory)
            .unwrap()
            .unwrap();
        let record = bind_outline_review("VERDICT: REJECT\nREVISE: open\n补充实验操作。", &draft).unwrap();
        let scoped = outline_review_for(&draft, &record).unwrap();
        let evidence = json!({
            "open": {"code":["DUPLICATE_BODY"],"caller_hints":["KEEP_CALLER"],
                     "supporting_evidence":["KEEP_SUPPORT"],"experiment_cases":["STALE_CASE"]},
            "finish":{"code":["OUT_OF_SCOPE"]}
        }).to_string();
        let context = scoped.repair_prompt(cwd, &draft, &raw, Some(&evidence), &inventory)
            .unwrap().unwrap();
        assert!(context.contains(r#""action":"开启""#) && context.contains(r#""action":"关闭""#));
        assert!(context.contains("KEEP_CALLER") && context.contains("KEEP_SUPPORT"));
        assert!(!context.contains("STALE_CASE") && !context.contains("OUT_OF_SCOPE"));
        assert!(!context.contains("DUPLICATE_BODY"), "{context}");
        assert!(prompt.contains("coverage.contrast.expected.executed"));
        assert!(prompt.contains(r#""expected":false"#));
        let repair = |flag: Value| {
            let mut patch = json!({"articles":[{"key":"open","coverage":open["coverage"]}]});
            patch["articles"][0]["coverage"]["contrast"]["expected"]["executed"] = flag;
            review.apply(cwd, &draft, &raw, &patch.to_string(), &inventory, None)
        };
        let invalid = repair(json!("false")).unwrap_err();
        assert!(
            invalid.contains("articles[0].coverage.contrast.expected.executed"),
            "{invalid}"
        );
        // A rejected attempt can fail on a different field from the
        // checkpoint. Keep both pieces of information without changing scope.
        let mut mixed: Value = decode(&draft).unwrap();
        mixed["parts"][0]["chapters"][0]["articles"][1]["coverage"]["stages"] =
            json!(["branch", "result"]);
        mixed["parts"][0]["chapters"][0]["articles"][0]["coverage"]["stages"] =
            json!(["entry", "state"]);
        let mixed = compact(&mixed).unwrap();
        let status = verdict(check(&s, &decode(&mixed).unwrap()));
        let mut fixed = article("finish", 9, &["branch", "result"]);
        fixed["coverage"]["contrast"] = json!({"condition":"关闭日志","observe":"跳过写入"});
        let patch = json!({"articles":[{"key":"open","coverage":open["coverage"]},
            {"key":"finish","coverage":fixed["coverage"]}]});
        let recovered = gap_review(&mixed, &raw, &status)
            .unwrap()
            .apply(cwd, &mixed, &raw, &patch.to_string(), &inventory, None)
            .unwrap();
        let snapshot: Value = decode(&recovered).unwrap();
        let note = &snapshot[REPAIR_FEEDBACK][0];
        assert_eq!(note["articles"], json!(["open"]));
        assert_eq!(note["error"]["code"], "EXECUTION_MISMATCH");
        assert_eq!(note["error"]["expected"], false);
        assert_eq!(note["error"]["actual"], true);
        assert!(
            !normalize_outline_draft(cwd, &recovered, &raw, &inventory).contains(REPAIR_FEEDBACK)
        );
        let done = repair(json!(false)).unwrap();
        // A later editorial change must preserve the program-verified case
        // and flags, even when the model emits only a nested observation.
        let record = bind_outline_review(
            r#"{"status":"revise","reason":"补充对照观察","scope":["open"]}"#, &done
        ).unwrap();
        let revision = outline_review_for(&done,&record).unwrap();
        let revise = |delta:Value| revision.apply(cwd, &done, &raw,
            &json!({"articles":[{"key":"open","coverage":delta}]}).to_string(),
            &inventory,None);
        let updated = revise(json!({"contrast":{"observe":"关闭时未触发断点"}})).unwrap();
        let mut expected:Outline = decode(&done).unwrap();
        expected.parts[0].chapters[0].articles[0].coverage.as_mut().unwrap()
            .contrast.as_mut().unwrap().observe = "关闭时未触发断点".into();
        assert_eq!(decode::<Outline>(&updated).unwrap(),expected);
        let regressed=revise(json!({"contrast":{"expected":{"executed":true}}})).unwrap_err();
        assert!(regressed.contains("EXECUTION_MISMATCH"),"{regressed}");
        assert!(revise(json!({"case_id":"unknown"})).unwrap_err().contains("CASE_MISMATCH"));
        check(&s,&decode(&done).unwrap()).unwrap();
        let mut valid: Outline = decode(&done).unwrap();
        check(&s, &valid).unwrap();
        assert!(decode::<Outline>(&format!("{done} true")).is_err());
        let articles = &mut valid.parts[0].chapters[0].articles;
        let cases = s
            .route
            .as_ref()
            .unwrap()
            .review_cases(&articles[0])
            .unwrap();
        assert_eq!(cases[0][1]["expected"]["executed"], false);
        let mut duplicate: Article = decode(&compact(&articles[0]).unwrap()).unwrap();
        duplicate.key = "duplicate".into();
        duplicate.coverage.as_mut().unwrap().case_id = Some("unknown".into());
        articles.push(duplicate);
        let gaps = gaps(&s, &valid).unwrap();
        assert_eq!(gaps.edits, BTreeSet::from(["duplicate".into()]));
        assert!(gaps.verdict().unwrap_err().contains("CASE_MISMATCH"));
    }

    #[test]
    fn exact_entry_promotion_retains_existing_evidence_only_within_scope() {
        let mut first: Article = serde_json::from_value(article("first", 1, &["entry"])).unwrap();
        let entry: Source = serde_json::from_value(article("opening", 0, &["entry"])["source"].clone()).unwrap();
        let mut gaps = Gaps::default();
        gaps.issues.insert(Gap::Call("main".into(), "step1".into()));
        gaps.entry_call = Some((first.key.clone(), entry.clone()));
        let prior = gaps.entry_update(&first, &entry).unwrap();
        assert_eq!(prior.len(), 1);
        assert_eq!(prior[0].citation(), first.source.citation());
        assert!(gaps.entry_update(&first, &first.source).is_none());
        gaps.issues.insert(Gap::EntryStage);
        assert!(gaps.entry_update(&first, &entry).is_none());
        gaps.issues.remove(&Gap::EntryStage);
        first.supporting_sources = vec![entry.clone(); MAX_SUPPORTING_SOURCES];
        assert!(gaps.entry_update(&first, &entry).is_none());
    }

    #[tokio::test]
    async fn repair_fills_reserve_evidence_and_respect_existing_capacity() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let mut group = profile.groups.into_iter().find(|g| g.has_fixed_pair()).unwrap();
        group.terms = vec!["main".into()];
        group.requires = None;
        group.entry = None;
        group.compare = Some("step2".into());
        group.edges = vec![
            ["main".into(),"step1".into()], ["step1".into(),"step2".into()],
            ["step2".into(),"step3".into()], ["step3".into(),"step4".into()],
        ];
        s.route.as_mut().unwrap().groups = vec![group];
        let mut first = article("open", 0, &["entry"]);
        first["supporting_sources"] = json!([article("aux",1,&[])["source"]]);
        let mut end = article("end", 3, &["result"]);
        end["source"]["end"] = json!(2);
        let mut outline: Outline = serde_json::from_value(json!({"title":"main","promise":"跟踪请求",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[first,end]}]}]})).unwrap();
        let report = gaps(&s, &outline).unwrap();
        let edits = report.citation_edits(cwd, &s, &outline);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0]["add_sources"][0]["start"], 2);
        for n in 6..8 {
            outline.parts[0].chapters[0].articles[0].supporting_sources.push(
                serde_json::from_value(article("other",n,&[])["source"].clone()).unwrap());
        }
        assert!(report.citation_edits(cwd, &s, &outline).is_empty());
        let reply = json!({"fills":[
            {"id":"call-step2","title":"固定对照","question":"对照如何运行？"},
            {"id":"call-step1","title":"分配路径","question":"怎样申请？",
             "coverage":{"condition":"申请内存","observe":"观察返回值"}}
        ]});
        let result = report.expand_fills(cwd, &s, &outline, &reply.to_string()).unwrap().unwrap();
        let patch: Value = decode(&result).unwrap();
        let items = patch["insertions"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        let fixed = items.iter().find(|v| v["article"]["key"] == "call-step2").unwrap();
        assert!(fixed["article"]["coverage"]["case_id"].is_string());
        assert_eq!(fixed["article"]["coverage"]["stages"], json!(["branch"]));
        assert_eq!(fixed["article"]["source"]["start"], 2);
        let mut foreign = reply.clone();
        foreign["fills"][1]["coverage"] = json!({
            "condition":"在 TOMBSTONE_KEY 失效时调用 entry_tombstone",
            "observe":"检查 rgl_remove_no_free 删除记录"
        });
        let result = report.expand_fills(cwd, &s, &outline, &foreign.to_string()).unwrap().unwrap();
        let patch: Value = decode(&result).unwrap();
        assert_eq!(patch["insertions"].as_array().unwrap().len(), 1);
        assert_eq!(patch["insertions"][0]["article"]["key"], "call-step2");
        let mut duplicates = reply.clone();
        duplicates["fills"].as_array_mut().unwrap().push(reply["fills"][0].clone());
        let result = report.expand_fills(cwd, &s, &outline, &duplicates.to_string()).unwrap().unwrap();
        let patch: Value = decode(&result).unwrap();
        assert_eq!(patch["insertions"].as_array().unwrap().len(), 1);
        assert_eq!(patch["insertions"][0]["article"]["key"], "call-step1");
    }

    #[tokio::test]
    async fn later_branch_can_precede_two_already_ordered_successors() {
        let dir = fixture();
        let cwd = dir.path();
        std::fs::write(cwd.join("f1.rs"), "fn step1() {\n step2();\n step3();\n}").unwrap();
        git(cwd, &["-c", "user.name=Book", "-c", "user.email=book@example.invalid",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "branch", "f1.rs"]).unwrap();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups = vec![serde_json::from_value(json!({
            "terms":["main"],"edges":[["main","step1"],["step1","step2"],["step1","step3"],
                ["step2","step3"],["step3","step4"]]
        })).unwrap()];
        let mut left = article("left", 2, &["state"]);
        left["source"]["end"] = json!(2);
        left["after"] = json!(["start"]);
        let mut right = article("right", 3, &["result"]);
        right["source"]["end"] = json!(2);
        right["after"] = json!(["left"]);
        let mut outline: Outline = serde_json::from_value(json!({"title":"main","promise":"跟踪请求",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[article("start",0,&["entry"]),left,right]}]}]})).unwrap();
        let report = gaps(&s, &outline).unwrap();
        let reply = json!({"fills":[{"id":"call-step1","title":"检查 bin->lock",
            "question":"size<=8 时如何分流？","coverage":{"condition":"申请内存","observe":"读取结果"}}]});
        let patch = report.expand_fills(cwd, &s, &outline, &reply.to_string()).unwrap().unwrap();
        let mut items: Vec<Insertion> = serde_json::from_value(decode::<Value>(&patch).unwrap()["insertions"].clone()).unwrap();
        placement::schedule(cwd, &s, &mut outline, &mut items).unwrap();
        assert_eq!(items[0].article.title, "检查 bin→lock");
        assert_eq!(items[0].article.question, "size≤8 时如何分流？");
        assert_eq!(items[0].article.after, ["start"]);
        insert(&mut outline, &["start".into(), "left".into(), "right".into()], items).unwrap();
        let pages: Vec<_> = outline_articles(&outline).collect();
        assert_eq!(pages[1].key, "call-step1");
        assert_eq!(pages[3].after, ["left", "call-step1"]);
    }

    #[tokio::test]
    async fn later_comparison_is_not_a_prerequisite_of_its_own_example() {
        let dir = fixture();
        let cwd = dir.path();
        std::fs::write(cwd.join("f1.rs"), "fn step1() {\n step2();\n step5();\n}").unwrap();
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
                "-qam",
                "Comparison",
            ],
        )
        .unwrap();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups = serde_json::from_value(json!([{
            "terms":["main"],"edges":[["step1","step2"],["step1","step5"],["step2","step3"],["step3","step4"]]
        }])).unwrap();
        let run = |last_line| {
            let mut example = article("example", 3, &["state"]);
            example["source"]["end"] = json!(2);
            example["after"] = json!(["start"]);
            let mut comparison = article("compare", 1, &["branch"]);
            comparison["coverage"]["contrast"] = json!({"condition":"另一侧","observe":"观察变化"});
            comparison["after"] = json!(["example"]);
            comparison["source"]["end"] = json!(last_line);
            let mut outline: Outline = serde_json::from_value(json!({"title":"main","promise":"跟踪请求",
                "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
                "articles":[article("start",0,&["entry"]),example,comparison]}]}]})).unwrap();
            let mut middle = article("middle", 2, &["state"]);
            middle["source"]["end"] = json!(2);
            let mut items: Vec<Insertion> =
                serde_json::from_value(json!([{"article":middle}])).unwrap();
            placement::schedule(cwd, &s, &mut outline, &mut items)?;
            assert_eq!(
                outline_articles(&outline).last().unwrap().after,
                ["example"]
            );
            Ok::<_, String>(items.remove(0).article)
        };
        assert_eq!(run(3).unwrap().after, ["start"]);
        assert!(run(2).is_err());
    }

    #[tokio::test]
    async fn isolated_branch_needs_a_unique_verified_prerequisite() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups = serde_json::from_value(json!([
            {"terms":["main"],"edges":[["main","step1"],["step3","step4"]]},
            {"terms":["optional"],"requires":"main","edges":[["step7","step8"]]}
        ]))
        .unwrap();
        let page = |key: &str, i| {
            let mut a = article(key, i, &["state"]);
            if i > 0 {
                a["source"]["end"] = json!(2);
            }
            a
        };
        let run = |last| {
            let mut outline: Outline = serde_json::from_value(json!({"title":"main optional","promise":"跟踪请求",
                "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
                "articles":[page("start",0),page("end",last)]}]}]})).unwrap();
            let mut items: Vec<Insertion> =
                serde_json::from_value(json!([{"article":page("extra",7)}])).unwrap();
            placement::schedule(cwd, &s, &mut outline, &mut items)?;
            Ok::<_, String>(items.remove(0).article)
        };
        assert_eq!(run(5).unwrap().after, ["start"]);
        assert!(run(3).is_err());
    }

    #[tokio::test]
    async fn graph_orders_content_only_insertions_and_preserves_writing_dependencies() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups = vec![serde_json::from_value(json!({
            "terms":["main"],"edges":[["main","step1"],["step1","step2"],["step2","step3"],["step3","step4"]]
        })).unwrap()];
        let page = |key: &str, i| {
            let mut a = article(key, i, &["state"]);
            if i > 0 {
                a["source"]["end"] = json!(2);
            }
            a
        };
        let mut end = page("end", 3);
        end["after"] = json!(["start"]);
        end.as_object_mut().unwrap().remove("write_after");
        let initial = json!({"title":"main","promise":"跟踪请求",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[page("start",0),end]}]}]});
        let run = |pages: Vec<Value>| {
            let mut outline: Outline = serde_json::from_value(initial.clone()).unwrap();
            let mut items: Vec<Insertion> = pages
                .into_iter()
                .map(|a| serde_json::from_value(json!({"article":a})).unwrap())
                .collect();
            placement::schedule(cwd, &s, &mut outline, &mut items)?;
            insert(&mut outline, &["start".into(), "end".into()], items)?;
            Ok::<_, String>(outline)
        };
        let a = page("z", 1);
        let b = page("a", 2);
        let outline = run(vec![b.clone(), a.clone()]).unwrap();
        assert_eq!(json!(outline), json!(run(vec![a, b]).unwrap()));
        let pages: Vec<_> = outline_articles(&outline).collect();
        assert_eq!(
            pages.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(),
            ["start", "z", "a", "end"]
        );
        assert_eq!(pages[1].after, ["start"]);
        assert!(pages[2].after.contains(&"z".into()));
        assert!(pages[2].writing_dependencies().is_empty());
        assert_eq!(pages[3].after, ["start", "a"]);
        assert_eq!(pages[3].writing_dependencies(), ["start"]);
        assert!(run(vec![page("disconnected", 6)]).is_err());
        let original: Outline = serde_json::from_value(initial.clone()).unwrap();
        let gaps = gaps(&s, &original).unwrap();
        let prompt = gaps.fill_prompt(cwd, &s, &original).unwrap();
        assert!(prompt.contains("call-step1") && !prompt.contains("anchor"));
        let fill = |i| json!({"id":format!("call-step{i}"),"title":format!("第{i}步"),"question":format!("第{i}步如何运行？"),"coverage":page("ignored",i)["coverage"]});
        let expand = |fills: Value| {
            gaps.expand_fills(cwd, &s, &original, &json!({"fills":fills}).to_string())
        };
        assert!(expand(json!([fill(1), fill(1)])).is_err());
        assert!(expand(json!([fill(6)])).is_err());
        let reply = expand(json!([fill(2), fill(1)])).unwrap().unwrap();
        let articles: Value = decode(&reply).unwrap();
        let bound = run(articles["insertions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["article"].clone())
            .collect())
        .unwrap();
        check(&s, &bound).unwrap();
        let pages: Vec<_> = outline_articles(&bound).collect();
        assert_eq!(pages[1].source.symbol, "step1");
        assert_eq!(pages[1].source.start, 2);
        assert!(pages[2].after.contains(&"call-step1".into()));
    }

    #[tokio::test]
    async fn missing_entry_can_be_inserted_before_an_otherwise_valid_outline() {
        let dir = fixture();
        let cwd = dir.path();
        let raw = survey(cwd, "").await.unwrap();
        let s: Survey = decode(&raw).unwrap();
        let mut branch = article("dispatch", 1, &["branch"]);
        branch["coverage"]["contrast"] = json!({"condition":"清空缓存","observe":"读取后端"});
        let draft=json!({"title":"跟踪请求","promise":"跟踪 main 的流程",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[branch,article("finish",9,&["state","result"])]}]}]}).to_string();
        let mut outline: Outline = decode(&draft).unwrap();
        let checked = verdict(validate_outline(cwd, &s, &mut outline, &Default::default()));
        let review = gap_review(&draft, &raw, &checked).expect("missing entry needs scoped repair");
        assert!(
            review
                .repair_prompt(cwd, &draft, &raw, None, &Default::default())
                .unwrap()
                .unwrap()
                .contains("仍缺阶段 entry")
        );
        let apply = |stage: &str| {
            let patch = json!({"articles":[],"insertions":[{"anchor":"dispatch","position":"before","prerequisite":true,"article":article("open",0,&[stage])}]});
            review.apply(
                cwd,
                &draft,
                &raw,
                &patch.to_string(),
                &Default::default(),
                None,
            )
        };
        assert!(apply("state").unwrap_err().contains("第一篇"));
        let repaired: Outline = decode(&apply("entry").unwrap()).unwrap();
        check(&s, &repaired).unwrap();
        assert_eq!(outline_articles(&repaired).nth(1).unwrap().after, ["open"]);
        outline.parts[0].chapters[0].articles[0]
            .coverage
            .as_mut()
            .unwrap()
            .condition
            .clear();
        let invalid = verdict(validate_outline(cwd, &s, &mut outline, &Default::default()));
        assert!(gap_review(&draft, &raw, &invalid).is_none());
    }

    #[tokio::test]
    async fn pinned_entry_requires_its_stage_and_can_recover_a_stranded_checkpoint() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups.push(Group {
            requires: None,
            entry: Some("main".into()),
            compare: None,
            experiment: None,
            cases: None,
            terms: vec!["main".into()],
            edges: vec![["main".into(), "step1".into()]],
        });
        let raw = compact(&s).unwrap();
        let mut branch = article("dispatch", 1, &["branch"]);
        branch["coverage"]["contrast"] = json!({"condition":"清空缓存","observe":"读取后端"});
        let make = |promise: &str, articles: Vec<Value>| {
            json!({"title":"跟踪请求","promise":promise,
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":articles}]}]}).to_string()
        };
        let review = |draft: &str| {
            let mut outline: Outline = decode(draft).unwrap();
            let status = verdict(
                validate_outline(cwd, &s, &mut outline, &Default::default())
                    .and_then(|_| check(&s, &outline)),
            );
            gap_review(draft, &raw, &status).expect("entry must be locally repairable")
        };
        let last = article("finish", 9, &["state", "result"]);
        let draft = make(
            "跟踪 main 到 step8 的流程",
            vec![branch.clone(), last.clone()],
        );
        let mut open = article("open", 0, &["state"]);
        let insert = |a: &Value| {
            let patch = json!({"articles":[],"insertions":[{"anchor":"dispatch","position":"before","article":a}]});
            review(&draft).apply(
                cwd,
                &draft,
                &raw,
                &patch.to_string(),
                &Default::default(),
                None,
            )
        };
        assert!(insert(&open).unwrap_err().contains("entry"));
        let stranded = make("跟踪 main 的流程", vec![open.clone(), branch, last]);
        open["coverage"]["stages"] = json!(["entry"]);
        assert!(insert(&open).is_ok());
        let repair = review(&stranded);
        let apply = |edit: Value| {
            repair.apply(
                cwd,
                &stranded,
                &raw,
                &json!({"articles":[edit]}).to_string(),
                &Default::default(),
                None,
            )
        };
        let mut edit = json!({"key":"open","coverage":open["coverage"]});
        let fixed: Outline = decode(&apply(edit.clone()).unwrap()).unwrap();
        check(&s, &fixed).unwrap();
        assert!(missing_stages(&fixed).is_empty());
        assert_eq!(pinned_entry(&s, &fixed), Some("open"));
        assert_eq!(pinned_entry(&s, &decode(&stranded).unwrap()), None);
        edit["title"] = json!("无关改动");
        assert!(apply(edit).unwrap_err().contains("只允许修订 coverage"));
    }

    #[tokio::test]
    async fn staged_insertions_resume_before_result_and_require_it_to_finish() {
        let dir = fixture();
        let cwd = dir.path();
        let raw = survey(cwd, "").await.unwrap();
        let s: Survey = decode(&raw).unwrap();
        let mut branch = article("dispatch", 1, &["branch"]);
        branch["coverage"]["contrast"] = json!({"condition":"清空缓存","observe":"读取后端"});
        let draft=json!({"title":"跟踪请求","promise":"跟踪 main 到 step8 的流程",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[branch, article("store", 2, &["state"])]}]}]}).to_string();
        let check_draft = |draft: &str| {
            let mut outline: Outline = decode(draft).unwrap();
            verdict(
                validate_outline(cwd, &s, &mut outline, &Default::default())
                    .and_then(|_| check(&s, &outline)),
            )
        };
        let apply = |draft: &str, item: Value| {
            let review = gap_review(draft, &raw, &check_draft(draft)).unwrap();
            review.apply(
                cwd,
                draft,
                &raw,
                &json!({"articles":[],"insertions":[item]}).to_string(),
                &Default::default(),
                None,
            )
        };
        let entry =
            json!({"anchor":"dispatch","position":"before","article":article("open",0,&["entry"])});
        let mut malformed = entry.clone();
        malformed["article"]["coverage"]["observe"] = json!("");
        assert!(apply(&draft, malformed).is_err());
        let mut covered: Value = decode(&draft).unwrap();
        covered["parts"][0]["chapters"][0]["articles"][0]["coverage"]["stages"] =
            json!(["entry", "branch"]);
        let displaced =
            json!({"anchor":"dispatch","position":"before","article":article("open",0,&["state"])});
        assert!(
            apply(&covered.to_string(), displaced)
                .unwrap_err()
                .contains("第一篇")
        );
        let partial = apply(&draft, entry).unwrap();
        let status = check_draft(&partial);
        assert!(status.contains("剩余缺口数 1") && status.contains("step8"));
        let history = vec![("check".into(), None, status)];
        assert!(pending_gap_repair(&history, Some(1), &partial, &raw));
        let finish = |stage: &str| json!({"anchor":"store","position":"after","article":article("finish",8,&[stage])});
        assert!(
            apply(&partial, finish("state"))
                .unwrap_err()
                .contains("result")
        );
        let done = apply(&partial, finish("result")).unwrap();
        assert!(check_draft(&done).starts_with("VERDICT: PASS"));
        let outline: Outline = decode(&done).unwrap();
        assert_eq!(
            outline_articles(&outline)
                .map(|a| a.key.as_str())
                .collect::<Vec<_>>(),
            ["open", "dispatch", "store", "finish"]
        );
    }

    #[tokio::test]
    async fn mixed_repairs_keep_experiment_edits_local_and_reject_redundant_insertions() {
        let dir = fixture();
        let cwd = dir.path();
        let raw = survey(cwd, "").await.unwrap();
        let s: Survey = decode(&raw).unwrap();
        let open = article("open", 0, &["entry", "branch"]);
        let finish = article("finish", 9, &["state", "result"]);
        let draft=json!({"title":"跟踪请求","promise":"跟踪 main 到 step8 的流程",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[open,finish]}]}]}).to_string();
        let review =
            gap_review(&draft, &raw, &verdict(check(&s, &decode(&draft).unwrap()))).unwrap();
        let apply = |patch: &Value| {
            review.apply(
                cwd,
                &draft,
                &raw,
                &patch.to_string(),
                &Default::default(),
                None,
            )
        };
        let mut coverage = open["coverage"].clone();
        coverage["contrast"] = json!({"condition":"清空缓存后提交","observe":"读取后端"});
        let mut patch = json!({"articles":[{"key":"open","coverage":coverage}],
            "insertions":[{"anchor":"finish","position":"before","article":article("step-eight",8,&["state"])}]});
        let mut extra = article("copy", 8, &["state"]);
        extra["question"] = json!("第八步重复观察什么？");
        extra["coverage"]["observe"] = json!("查看第八步的值");
        patch["insertions"]
            .as_array_mut()
            .unwrap()
            .push(json!({"anchor":"finish","position":"before","article":extra}));
        let redundant = apply(&patch);
        patch["insertions"].as_array_mut().unwrap().pop();
        patch["articles"][0]["title"] = json!("擅自改动标题");
        let unauthorized = apply(&patch);
        assert!(
            redundant.is_err() && unauthorized.is_err(),
            "redundant accepted={}, unauthorized accepted={}",
            redundant.is_ok(),
            unauthorized.is_ok()
        );
        patch["articles"][0]
            .as_object_mut()
            .unwrap()
            .remove("title");
        let result = apply(&patch).unwrap();
        let done: Outline = decode(&result).unwrap();
        assert_eq!(outline_articles(&done).count(), 3);
        check(&s, &done).unwrap();
    }

    #[tokio::test]
    async fn failed_insertions_keep_only_independent_repairs() {
        let dir = fixture();
        let cwd = dir.path();
        let raw = survey(cwd, "").await.unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let mut open = article("open", 0, &["entry", "branch"]);
        open["coverage"]["contrast"] = json!({"condition":"清空缓存","observe":"读取后端"});
        let draft=json!({"title":"跟踪请求","promise":"跟踪 main 到 step2、step3、step4、step8 的流程",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[open,article("finish",9,&["state","result"])]}]}]}).to_string();
        let status = verdict(check(&survey, &decode(&draft).unwrap()));
        let review = gap_review(&draft, &raw, &status).unwrap();
        let insert = |i| json!({"anchor":"finish","position":"before","article":article(&format!("add-{i}"),i,&["state"])});
        let apply = |items: Value| {
            review.apply(
                cwd,
                &draft,
                &raw,
                &json!({"insertions":items}).to_string(),
                &Default::default(),
                None,
            )
        };
        for field in ["after", "write_after"] {
            let mut bad = insert(3);
            bad["article"][field] = json!(["add-2"]);
            bad["article"]["source"]["start"] = json!(0);
            let mut dependent = insert(4);
            dependent["article"][field] = json!(["add-3"]);
            let partial = apply(json!([insert(2), bad, dependent, insert(8)])).unwrap();
            let outline: Outline = decode(&partial).unwrap();
            assert_eq!(
                outline_articles(&outline)
                    .map(|a| a.key.as_str())
                    .collect::<Vec<_>>(),
                ["open", "add-8", "finish"]
            );
            assert_eq!(
                gaps(&survey, &outline).unwrap().missing,
                BTreeSet::from(["step2".into(), "step3".into(), "step4".into()])
            );
            assert!(apply(json!([insert(2), bad, dependent])).is_err());
            bad["article"]["source"]["start"] = json!(1);
            let partial=apply(json!([insert(2),bad,dependent,{"anchor":"finish","position":"before","article":{"key":"invalid"}}])).unwrap();
            let outline: Outline = decode(&partial).unwrap();
            assert_eq!(
                outline_articles(&outline)
                    .map(|a| a.key.as_str())
                    .collect::<Vec<_>>(),
                ["open", "add-2", "add-3", "add-4", "finish"]
            );
        }
        assert!(apply(json!([insert(2), insert(2), insert(8)])).is_err());
    }

    #[tokio::test]
    async fn partial_repairs_shrink_scope_without_approving_an_incomplete_draft() {
        let dir = fixture();
        let cwd = dir.path();
        let raw = survey(cwd, "").await.unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let first = article("open", 0, &["entry", "branch"]);
        let next = article("dispatch", 1, &["branch", "state"]);
        let last = article("finish", 9, &["result"]);
        let draft=json!({"title":"跟踪请求","promise":"跟踪 main 的流程","parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现","articles":[first,next,last]}]}]}).to_string();
        let status = |raw: &str| verdict(check(&survey, &decode(raw).unwrap()));
        let start = status(&draft);
        assert!(start.contains("剩余缺口数 2"));
        let legacy = start.replace("剩余缺口数 2\n", "");
        assert!(gap_review(&draft, &raw, &legacy).is_some());
        let patch = |base: &str, article: &Value| {
            let review = gap_review(base, &raw, &status(base)).unwrap();
            let update =
                json!({"articles":[{"key":article["key"],"coverage":article["coverage"]}]});
            review.apply(
                cwd,
                base,
                &raw,
                &update.to_string(),
                &Default::default(),
                None,
            )
        };
        let mut bad = first.clone();
        bad["coverage"]["stages"] = json!(["entry"]);
        assert!(patch(&draft, &bad).unwrap_err().contains("保留 branch"));
        let mut fixed = first;
        fixed["coverage"]["contrast"] = json!({"condition":"清空缓存后提交","observe":"读取后端"});
        let partial = patch(&draft, &fixed).unwrap();
        let review = gap_review(&draft, &raw, &start).unwrap();
        let valid = json!({"key":"open","coverage":fixed["coverage"]});
        let mut invalid = json!({"key":"dispatch","coverage":next["coverage"]});
        invalid["coverage"]["contrast"] = json!({"condition":"不完整的实验","observe":""});
        let mixed = |items: Value| {
            review.apply(
                cwd,
                &draft,
                &raw,
                &json!({"articles":items}).to_string(),
                &Default::default(),
                None,
            )
        };
        let recovered = mixed(json!([valid, invalid])).unwrap();
        let retry = |snapshot: &str| {
            assert_eq!(
                decode::<Outline>(snapshot).unwrap(),
                decode::<Outline>(&partial).unwrap()
            );
            let check = status(snapshot);
            assert_eq!(check, status(&partial));
            let review = gap_review(snapshot, &raw, &check).unwrap();
            assert_eq!(review.articles.as_deref().unwrap(), ["dispatch"]);
            review
                .repair_prompt(cwd, snapshot, &raw, None, &Default::default())
                .unwrap()
                .unwrap()
        };
        let prompt = retry(&recovered);
        assert!(prompt.contains("coverage.contrast.observe"));
        assert!(!prompt.contains("不完整的实验"));
        invalid["coverage"]["contrast"]["observe"] = json!(false);
        let malformed = mixed(json!([invalid, valid])).unwrap();
        assert!(retry(&malformed).contains("articles[0].coverage.contrast.observe"));
        assert!(!retry(&partial).contains("coverage.contrast.observe"));
        assert!(mixed(json!([valid, valid, invalid])).is_err());
        assert!(mixed(json!([valid,{"key":"finish","coverage":null}])).is_err());
        let partial = recovered;
        let remaining = status(&partial);
        assert!(remaining.starts_with("VERDICT: REJECT") && remaining.contains("剩余缺口数 1"));
        let mut history = vec![(
            "check".to_string(),
            Some("outline_check".to_string()),
            remaining.clone(),
        )];
        assert!(pending_gap_repair(&history, Some(1), &partial, &raw));
        assert!(!pending_gap_repair(&history, Some(2), &partial, &raw));
        assert!(!pending_gap_repair(&history, None, &partial, &raw));
        assert!(!pending_gap_repair(&history, Some(1), &draft, &raw));
        history.push((
            "draft".into(),
            Some("outline_draft".into()),
            partial.clone(),
        ));
        assert!(!pending_gap_repair(&history, Some(1), &partial, &raw));
        assert!(!remaining.contains("open 缺少"));
        assert!(gap_review(&partial, &raw, &start).is_none());
        assert!(patch(&partial, &fixed).unwrap_err().contains("未经授权"));
        let mut second = next;
        second["coverage"]["contrast"] = json!({"condition":"重复投递","observe":"检查去重记录"});
        let done = patch(&partial, &second).unwrap();
        assert_eq!(status(&done), "VERDICT: PASS");
        assert!(!done.contains("coverage.contrast.observe"));
        assert!(revised_articles(&done).is_none());
    }

    #[tokio::test]
    async fn repeated_call_focus_preserves_every_site_or_declines() {
        let repo = fixture();
        let cwd = repo.path();
        let body = format!(
            "fn step8() {{\n{}    step9();\n{}    step9();\n}}\n",
            "    // padding\n".repeat(26),
            "    // retry\n".repeat(10),
        );
        std::fs::write(cwd.join("f8.rs"), body).unwrap();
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
                "-qam",
                "Repeated call",
            ],
        )
        .unwrap();
        let s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let mut gaps = Gaps::default();
        gaps.issues
            .insert(Gap::Call("step8".into(), "step9".into()));
        let mut source: Source =
            serde_json::from_value(article("open", 8, &[])["source"].clone()).unwrap();
        source.end = 38;
        gaps.focus_call(cwd, &s, &mut source);
        assert_eq!((source.start, source.end), (1, 38));
        source.end = 40;
        gaps.focus_call(cwd, &s, &mut source);
        assert!(source.start <= 28 && source.end >= 39 && source.end - source.start < MAX_EXCERPT);
    }

    #[tokio::test]
    async fn gap_excerpt_requires_one_pinned_call_inside_the_submitted_range() {
        let repo = fixture();
        let cwd = repo.path();
        let body = format!(
            "fn step8() {{\n{}    step9();\n}}\n",
            "    // padding\n".repeat(36)
        );
        std::fs::write(cwd.join("f8.rs"), body).unwrap();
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
                "-qam",
                "Long call",
            ],
        )
        .unwrap();
        let s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let mut gaps = Gaps::default();
        gaps.issues
            .insert(Gap::Call("step8".into(), "step9".into()));
        let mut source: Source =
            serde_json::from_value(article("open", 8, &[])["source"].clone()).unwrap();
        source.end = 31;
        gaps.focus_call(cwd, &s, &mut source);
        assert_eq!((source.start, source.end), (1, 31));
        source.start = 4;
        source.end = 39;
        let mut ambiguous = source.clone();
        gaps.focus_call(cwd, &s, &mut source);
        assert_eq!((source.start, source.end), (16, 39));
        gaps.issues
            .insert(Gap::Call("step7".into(), "step8".into()));
        let mut parent = article("open", 7, &[])["source"].clone();
        parent["end"] = json!(2);
        let patch = |sources: Value| {
            json!({"articles":[],"insertions":[{"article":{
                "source":"这段说明不能充当源码证据","supporting_sources":sources,"after":"intro","write_after":"intro"
            }}]})
            .to_string()
        };
        let raw = patch(json!([parent, ambiguous]));
        let repaired: Value =
            decode(&gaps.recover_insertion_sources(cwd, &s, &raw).unwrap()).unwrap();
        let row = &repaired["insertions"][0]["article"];
        assert_eq!(row["source"], parent);
        assert_eq!(row["after"], json!(["intro"]));
        assert_eq!(row["write_after"], json!(["intro"]));
        assert_eq!(row["supporting_sources"], json!([source]));
        for invalid in [
            json!([]),
            json!([ambiguous, parent]),
            json!([parent, parent]),
        ] {
            assert!(gaps
                .recover_insertion_sources(cwd, &s, &patch(invalid))
                .is_none());
        }
        gaps.issues
            .insert(Gap::Call("step8".into(), "other".into()));
        gaps.focus_call(cwd, &s, &mut ambiguous);
        assert_eq!((ambiguous.start, ambiguous.end), (4, 39));
    }

    #[tokio::test]
    async fn compare_siblings_share_only_engine_generated_excerpts() {
        let dir = fixture();
        let cwd = dir.path();
        std::fs::write(cwd.join("f8.rs"), "fn step8() {\n step9();\n step7();\n}").unwrap();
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
                "-qam",
                "Sibling calls",
            ],
        )
        .unwrap();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let mut group = profile
            .groups
            .into_iter()
            .find(|g| g.has_fixed_pair())
            .unwrap();
        group.terms = vec!["main".into()];
        group.entry = None;
        group.compare = Some("step8".into());
        group.edges = vec![
            ["step8".into(), "step9".into()],
            ["step8".into(), "step7".into()],
        ];
        s.route.as_mut().unwrap().groups = vec![group];
        let mut target = article("finish", 9, &["branch"]);
        target["supporting_sources"] = json!([
            article("other", 7, &[])["source"],
            article("other", 6, &[])["source"]
        ]);
        let raw = json!({"title":"跟踪请求","promise":"跟踪 main 的流程",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[article("open",0,&["entry"]),target]}]}]});
        let mut outline: Outline = serde_json::from_value(raw).unwrap();
        let mut stages = BTreeMap::from([
            ("open".into(), vec!["entry".into()]),
            ("finish".into(), vec!["branch".into()]),
        ]);
        allocate_plan_calls(cwd, &s, &mut outline, &mut stages);
        let citations = &outline.parts[0].chapters[0].articles[1].supporting_sources;
        assert_eq!(citations.len(), 3);
        assert_eq!(json!(&citations[..2]), target["supporting_sources"]);
        assert_eq!(
            (
                citations[2].symbol.as_str(),
                citations[2].start,
                citations[2].end
            ),
            ("step8", 2, 3)
        );
        // A writer-supplied single-line excerpt must stay single-line.
        let original = &mut outline.parts[0].chapters[0].articles[1].supporting_sources[2];
        original.end = 2;
        let before = json!(outline);
        allocate_plan_calls(cwd, &s, &mut outline, &mut stages);
        assert_eq!(json!(outline), before);

        // The fixed pair has exactly two arms. The existing citation of
        // step8 -> step9 pins the owner of the other arm. The question also
        // identifies the preceding hop into step8.
        s.route.as_mut().unwrap().groups[0]
            .edges
            .push(["step7".into(), "step8".into()]);
        let finish = &mut outline.parts[0].chapters[0].articles[1];
        finish.question = "step7 怎样经 step8 进入 step9？".into();
        finish.supporting_sources.drain(..2);
        let mut no_anchor: Outline = serde_json::from_value(json!(outline)).unwrap();
        no_anchor.parts[0].chapters[0].articles[1].supporting_sources[0].end = 1;
        no_anchor.parts[0].chapters[0].articles[1].supporting_sources[0].start = 1;
        allocate_plan_calls(cwd, &s, &mut no_anchor, &mut stages);
        assert!(!no_anchor.parts[0].chapters[0].articles[1]
            .supporting_sources
            .iter()
            .any(|s| s.symbol == "step7" || (s.symbol == "step8" && s.end == 3)));
        allocate_plan_calls(cwd, &s, &mut outline, &mut stages);
        let sources = &outline.parts[0].chapters[0].articles[1].supporting_sources;
        assert!(sources.iter().any(|s| s.symbol == "step8" && s.start == 3));
        assert!(sources.iter().any(|s| s.symbol == "step7" && s.start == 2));
    }

    #[tokio::test]
    async fn entry_order_preserves_membership_and_both_dependency_graphs() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups.push(Group {
            requires: None,
            entry: Some("main".into()),
            compare: None,
            experiment: None,
            cases: None,
            terms: vec!["main".into()],
            edges: vec![["main".into(), "step1".into()]],
        });
        let stages = BTreeMap::from([
            ("control".into(), vec!["entry".into()]),
            ("open".into(), vec!["entry".into()]),
            ("finish".into(), vec!["result".into()]),
        ]);
        let original = json!({"title":"跟踪请求","promise":"跟踪 main 的流程",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"control","title":"管理","goal":"复现",
            "articles":[article("control",9,&["entry"])]}]},
            {"title":"路径","goal":"跟踪","chapters":[{"key":"rest","title":"收尾","goal":"复现",
            "articles":[article("finish",2,&["result"])]},{"key":"start","title":"入口","goal":"跟踪",
            "articles":[article("open",0,&["entry"])]}]}]});
        let mut later: Outline = serde_json::from_value(original.clone()).unwrap();
        later.parts[1].chapters[1].articles[0].source =
            serde_json::from_value(article("callee", 1, &[])["source"].clone()).unwrap();
        allocate_plan_calls(cwd, &s, &mut later, &mut stages.clone());
        order_plan_entry(cwd, &s, &mut later, &stages).unwrap();
        let promoted = outline_articles(&later).next().unwrap();
        assert_eq!(promoted.key, "open");
        assert_eq!(promoted.supporting_sources[0].symbol, "main");

        let mut named: Outline = serde_json::from_value(original.clone()).unwrap();
        let first = &mut named.parts[0].chapters[0].articles[0];
        first
            .supporting_sources
            .push(serde_json::from_value(article("callee", 1, &[])["source"].clone()).unwrap());
        allocate_plan_calls(cwd, &s, &mut named, &mut stages.clone());
        assert_eq!(
            named.parts[0].chapters[0].articles[0]
                .supporting_sources
                .len(),
            1
        );
        named.parts[0].chapters[0].articles[0].title = "从 main 到 step1".into();
        allocate_plan_calls(cwd, &s, &mut named, &mut stages.clone());
        let first = &named.parts[0].chapters[0].articles[0];
        assert_eq!(first.source.symbol, "step9");
        assert_eq!(first.supporting_sources[1].symbol, "main");
        order_plan_entry(cwd, &s, &mut named, &stages).unwrap();
        assert_eq!(named.parts[0].title, "开始");

        let run = |o: &mut Outline| order_plan_entry(cwd, &s, o, &stages);
        let mut independent: Outline = serde_json::from_value(original.clone()).unwrap();
        run(&mut independent).unwrap();
        run(&mut independent).unwrap();
        assert_eq!(independent.parts[0].title, "路径");
        assert_eq!(independent.parts[0].chapters[0].key, "start");
        assert_eq!(
            outline_articles(&independent)
                .map(|a| a.key.as_str())
                .collect::<Vec<_>>(),
            ["open", "finish", "control"]
        );

        // A connected setup chapter is a genuine prerequisite. Neither
        // move the entry across it nor lose this boundary on final review.
        let mut prepared: Outline = serde_json::from_value(original.clone()).unwrap();
        prepared.parts[1].chapters.swap(0, 1);
        let entry = &mut prepared.parts[1].chapters[0].articles[0];
        entry.after = vec!["control".into()];
        entry.write_after = Some(entry.after.clone());
        let before = json!(prepared);
        run(&mut prepared).unwrap();
        assert_eq!(json!(prepared), before);
        check(&s, &prepared).unwrap();
        let mut missing: Outline = serde_json::from_value(before.clone()).unwrap();
        missing.parts[1].chapters[0].articles[0]
            .coverage
            .as_mut()
            .unwrap()
            .stages = vec!["state".into()];
        assert!(check(&s, &missing).unwrap_err().contains("entry"));
        let mut unrelated: Outline = serde_json::from_value(before).unwrap();
        unrelated.parts[1].chapters[0].articles[0].after.clear();
        assert!(run(&mut unrelated).is_err());
        assert!(check(&s, &unrelated).is_err());
        let mut premature = prepared;
        premature.parts[0].chapters[0].articles[0].source =
            serde_json::from_value(article("early", 1, &["entry"])["source"].clone()).unwrap();
        assert!(run(&mut premature).is_err());
        assert!(check(&s, &premature).is_err());

        for (index, field) in [
            (0, "after"),
            (1, "after"),
            (0, "write_after"),
            (1, "write_after"),
        ] {
            let mut blocked = original.clone();
            blocked["parts"][1]["chapters"][index]["articles"][0][field] = json!(["control"]);
            let mut outline: Outline = serde_json::from_value(blocked).unwrap();
            let before = json!(outline);
            let failure = run(&mut outline).unwrap_err();
            assert!(failure.message.contains("main → step1"));
            assert_eq!(
                failure
                    .issues
                    .iter()
                    .map(|i| i.path.as_str())
                    .collect::<Vec<_>>(),
                [
                    "/records/3/source",
                    "/records/3/title",
                    "/records/3/question"
                ]
            );
            assert_eq!(json!(outline), before);
        }
    }

    #[tokio::test]
    async fn fixed_comparison_replaces_only_a_redundant_stage_before_dispatch() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let mut comparison = profile
            .groups
            .into_iter()
            .find(|g| g.has_fixed_pair())
            .unwrap();
        comparison.terms = vec!["main".into()];
        comparison.entry = None;
        comparison.compare = Some("step8".into());
        comparison.edges = vec![["step8".into(), "step9".into()]];
        s.route.as_mut().unwrap().groups = vec![comparison];
        let mut gate = article("gate", 8, &["entry", "state"]);
        gate["source"]["end"] = json!(2);
        let mut other = article("other", 2, &["branch"]);
        other["coverage"]["contrast"] = json!({"condition":"第二种情况","observe":"其他结果"});
        let original = json!({"title":"跟踪请求","promise":"跟踪 main 的流程",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[article("open",0,&["entry","result"]),gate,other]}]}]});
        let survey = json!(s).to_string();
        let outline: Outline = decode(&original.to_string()).unwrap();
        let mut stages: BTreeMap<String, Vec<String>> = outline_articles(&outline)
            .map(|a| (a.key.clone(), a.coverage.as_ref().unwrap().stages.clone()))
            .collect();
        let mut plan = original.clone();
        for row in plan["parts"][0]["chapters"][0]["articles"]
            .as_array_mut()
            .unwrap()
        {
            row.as_object_mut().unwrap().remove("coverage");
        }
        let raw = json!({"_outline_plan":{"outline":plan,"stages":stages}}).to_string();
        let draft = records::Draft::start(cwd, &raw, &survey).unwrap().unwrap();
        let mut batch = json!({"articles":[{"key":"open"},{"key":"gate"},{"key":"other"}]});
        draft.prepare_batch(&mut batch);
        let mut reordered = json!({"articles":[{"key":"gate"},{"key":"other"},{"key":"gate"},{"key":"open"}]});
        draft.prepare_batch(&mut reordered);
        assert_eq!(batch, reordered);
        let mut omitted = json!({"articles":[{"key":"open"},{"key":"other"}]});
        draft.prepare_batch(&mut omitted);
        assert_eq!(batch, omitted);
        for extra in [json!({"key":"other"}), json!({"key":"foreign"})] {
            let mut bad = batch.clone();
            bad["articles"].as_array_mut().unwrap().push(extra);
            assert!(draft.check(&bad.to_string()).is_err());
        }
        let fixed = &batch["articles"][1]["coverage"];
        assert_eq!(fixed["stages"], json!(["state", "branch"]));
        assert!(fixed["case_id"].is_string() && fixed["contrast"]["case_id"].is_string());
        assert_eq!(
            batch["articles"][0]["coverage"]["stages"],
            json!(["entry", "result"])
        );
        let status = verdict(check(&s, &outline));
        let review = gap_review(&original.to_string(), &survey, &status).unwrap();
        let repaired = review
            .fixed_branch_repair(
                cwd,
                &original.to_string(),
                &survey,
                &Default::default(),
                None,
            )
            .unwrap();
        let repaired: Outline = decode(&repaired).unwrap();
        check(&s, &repaired).unwrap();
        assert_eq!(
            json!(outline_articles(&repaired).nth(1).unwrap().coverage),
            *fixed
        );

        stages.insert("open".into(), vec!["entry".into()]);
        stages.insert("gate".into(), vec!["state".into(), "result".into()]);
        let untouched = stages.clone();
        assert!(reserve_fixed_branches(cwd, &s, &outline, &mut stages).is_err());
        assert_eq!(stages, untouched);
        s.route
            .as_mut()
            .unwrap()
            .unresolved
            .push("step8 -> step9".into());
        reserve_fixed_branches(cwd, &s, &outline, &mut stages).unwrap();
        assert_eq!(stages, untouched);
    }

    #[tokio::test]
    async fn full_comparison_only_reserves_the_exact_missing_pinned_call() {
        let dir = fixture();
        let cwd = dir.path();
        std::fs::write(cwd.join("f8.rs"), "fn step8() {\n step9();\n step7();\n step6();\n step7();\n}").unwrap();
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
                "-qam",
                "two calls",
            ],
        )
        .unwrap();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let mut group = profile
            .groups
            .into_iter()
            .find(|g| g.has_fixed_pair())
            .unwrap();
        group.terms = vec!["main".into()];
        group.entry = None;
        group.compare = Some("step8".into());
        group.edges = vec![
            ["step8".into(), "step9".into()],
            ["step8".into(), "step7".into()],
        ];
        s.route.as_mut().unwrap().groups = vec![group];
        let mut gate = article("gate", 8, &["branch"]);
        gate["source"]["end"] = json!(2);
        gate["supporting_sources"] = json!((1..=3)
            .map(|i| article("item", i, &[])["source"].clone())
            .collect::<Vec<_>>());
        let mut a: Article = serde_json::from_value(gate).unwrap();
        let route = s.route.as_mut().unwrap();
        let mut incidental: Group = serde_json::from_value(json!(route.groups[0])).unwrap();
        incidental.compare = Some("step1".into());
        incidental.terms = vec!["other".into()];
        route.groups.push(incidental);
        assert!(route.fixed_batch_pair(&a, "main").is_some());
        assert!(route.fixed_batch_pair(&a, "main other").is_none());
        assert!(route.fixed_batch_pair(&a, "other").is_none());
        assert!(route.fixed_batch_pair(&a, "").is_none());
        let extension = fixed_call_extension(cwd, &s, &a).unwrap();
        assert_eq!(extension.start, 3);
        assert_eq!(extension.end, 5);
        let mut both = a.clone();
        let route = s.route.as_mut().unwrap();
        route.groups[0].edges.push(["step8".into(), "step6".into()]);
        both.supporting_sources.push(fixed_call_extension(cwd, &s, &both).unwrap());
        assert!(verified_extension(cwd, &s, &both));
        a.supporting_sources.push(extension);
        assert!(verified_extension(cwd, &s, &a));
        let mut pinned = a.clone();
        let mut pair = s.route.as_ref().unwrap().fixed_batch_pair(&a, "main").unwrap();
        pair["stages"] = json!(["branch"]);
        pinned.coverage = Some(serde_json::from_value(pair).unwrap());
        let patch = prose::citation_patch(cwd, &s, &pinned).unwrap();
        assert_eq!(patch["source"]["start"], 3);
        assert_eq!(patch["supporting_sources"][3]["start"], 2);
        pinned.source = serde_json::from_value(patch["source"].clone()).unwrap();
        pinned.supporting_sources = serde_json::from_value(patch["supporting_sources"].clone()).unwrap();
        assert!(verified_extension(cwd, &s, &pinned));
        pinned.supporting_sources.clear();
        let patch = prose::citation_patch(cwd, &s, &pinned).unwrap();
        assert_eq!(patch["source"]["start"], 1);
        assert_eq!(patch["source"]["end"], 6);
        assert_eq!(patch["supporting_sources"], json!([]));
        // A supporting-source finding can be fulfilled without changing
        // either side of the fixed experiment or accepting substring matches.
        let mut sample: Survey = decode(&compact(&s).unwrap()).unwrap();
        let Some(Cases::Structured(cases)) = &mut sample.route.as_mut().unwrap().groups[0].cases
            else { panic!() };
        cases[0].expected.symbol = "step9".into();
        cases[0].expected.executed = true;
        pinned.coverage.as_mut().unwrap().expected = Some(serde_json::from_value(json!(cases[0].expected)).unwrap());
        assert!(experiment_excerpt(cwd, &sample, &pinned, "核实 step99").is_none());
        let extra = experiment_excerpt(cwd, &sample, &pinned, "核实 step9 调用").unwrap();
        assert_eq!(extra.symbol, "step8");
        assert!(extra.start <= 2 && extra.end >= 2 && extra.end <= 6);
        pinned.supporting_sources.push(extra);
        assert!(experiment_excerpt(cwd, &sample, &pinned, "核实 step9").is_none());
        let coverage = a.coverage.take();
        assert!(!verified_extension(cwd, &s, &a));
        a.coverage = coverage;
        a.supporting_sources.last_mut().unwrap().end = 4;
        assert!(!verified_extension(cwd, &s, &a));
        a.supporting_sources.last_mut().unwrap().end = 5;
        s.route
            .as_mut()
            .unwrap()
            .unresolved
            .push("step8 -> step7".into());
        assert!(!verified_extension(cwd, &s, &a));
    }

    #[tokio::test]
    async fn plan_binds_only_unique_pinned_calls_before_experiments() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let mut comparison = profile
            .groups
            .into_iter()
            .find(|g| g.has_fixed_pair())
            .unwrap();
        comparison.terms = vec!["main".into()];
        comparison.entry = None;
        comparison.compare = Some("step8".into());
        comparison.edges = vec![["step8".into(), "step9".into()]];
        s.route.as_mut().unwrap().groups = vec![comparison];
        let draft = json!({"title":"跟踪请求","promise":"跟踪 main 的流程",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[article("open",0,&["entry"]),article("finish",9,&["result"])]}]}]});
        let run = |s: &Survey, raw: &Value, labels: &[&str]| {
            let mut outline: Outline = serde_json::from_value(raw.clone()).unwrap();
            let mut stages = BTreeMap::new();
            for a in &mut outline.parts[0].chapters[0].articles {
                a.coverage = None;
                stages.insert(
                    a.key.clone(),
                    labels.iter().map(|l| l.to_string()).collect(),
                );
            }
            allocate_plan_calls(cwd, s, &mut outline, &mut stages);
            let once = json!([outline, stages]);
            allocate_plan_calls(cwd, s, &mut outline, &mut stages);
            assert_eq!(json!([outline, stages]), once);
            (
                outline
                    .parts
                    .remove(0)
                    .chapters
                    .remove(0)
                    .articles
                    .remove(1),
                stages.remove("finish").unwrap(),
            )
        };
        let (owner, labels) = run(&s, &draft, &["result"]);
        assert_eq!(labels, ["result", "branch"]);
        assert_eq!(owner.source.symbol, "step9");
        assert_eq!(owner.supporting_sources.len(), 1);
        assert_eq!(owner.supporting_sources[0].path, "f8.rs");
        assert_eq!(owner.supporting_sources[0].start, 2);
        assert!(s.route.as_ref().unwrap().fixed_batch_pair(&owner, "main").is_some());
        assert!(run(&s, &draft, &["state", "result"])
            .0
            .supporting_sources
            .is_empty());
        let mut ambiguous = draft.clone();
        ambiguous["parts"][0]["chapters"][0]["articles"]
            .as_array_mut()
            .unwrap()
            .push(article("other", 9, &["state"]));
        assert!(run(&s, &ambiguous, &["result"])
            .0
            .supporting_sources
            .is_empty());
        s.route
            .as_mut()
            .unwrap()
            .unresolved
            .push("step8 -> step9".into());
        assert!(run(&s, &draft, &["result"]).0.supporting_sources.is_empty());
        s.route.as_mut().unwrap().unresolved.clear();
        s.route.as_mut().unwrap().groups[0].compare = None;
        let (ordinary, labels) = run(&s, &draft, &["result"]);
        assert_eq!(labels, ["result"]);
        assert_eq!(ordinary.supporting_sources.len(), 1);
        for calls in [json!([[1, "step9"]]), json!([[2, "step9"], [3, "step9"]])] {
            s.files.get_mut("f8.rs").unwrap()["result"]["definitions"][0]["calls"] = calls;
            assert!(run(&s, &draft, &["result"]).0.supporting_sources.is_empty());
        }

        // A primary call plus a named next hop can disambiguate a topic.
        s.files.get_mut("f8.rs").unwrap()["result"]["definitions"][0]["calls"] =
            json!([[2, "step9"]]);
        let mut linked = draft.clone();
        let mut parent = article("finish", 7, &["state"]);
        parent["source"]["end"] = json!(2);
        parent["question"] = json!("到达 step8 后走哪一步？");
        linked["parts"][0]["chapters"][0]["articles"][1] = parent;
        s.route.as_mut().unwrap().groups[0]
            .edges
            .push(["step7".into(), "step8".into()]);
        assert_eq!(
            run(&s, &linked, &["state"]).0.supporting_sources[0].symbol,
            "step8"
        );
        linked["parts"][0]["chapters"][0]["articles"][1]["question"] =
            json!("到达 step80 后走哪一步？");
        assert!(run(&s, &linked, &["state"]).0.supporting_sources.is_empty());

        let topic = &mut linked["parts"][0]["chapters"][0]["articles"][1];
        topic["source"]["end"] = json!(1);
        topic["question"] = json!("step8 如何调用 step9？");
        assert!(run(&s, &linked, &["state"])
            .0
            .supporting_sources
            .iter()
            .any(|source| source.symbol == "step8"));

        s.route.as_mut().unwrap().groups.clear();
        s.files.get_mut("f8.rs").unwrap()["result"]["definitions"][0]["calls"] =
            json!([[2, "step9"]]);
        let mut generic = draft.clone();
        generic["parts"][0]["chapters"][0]["articles"][0] = article("open", 8, &["entry"]);
        assert!(run(&s, &generic, &["result"])
            .0
            .supporting_sources
            .is_empty());
        generic["parts"][0]["chapters"][0]["articles"][1]["after"] = json!(["open"]);
        let (linked, labels) = run(&s, &generic, &["result"]);
        assert_eq!(labels, ["result"]);
        assert_eq!(linked.supporting_sources[0].symbol, "step8");
    }

    #[tokio::test]
    async fn disputed_prediction_requires_a_named_missing_branch_and_pinned_outcome() {
        let dir = fixture();
        let cwd = dir.path();
        let guarded = format!(
            "fn step1() {{\n\n\n if disabled() {{ return; }}\n{} step2();\n}}",
            "\n".repeat(22)
        );
        std::fs::write(cwd.join("f1.rs"), guarded).unwrap();
        git(cwd, &[
            "-c", "user.name=Book", "-c", "user.email=book@example.invalid",
            "-c", "core.hooksPath=/dev/null", "commit", "-qam", "guard before call",
        ]).unwrap();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        let profile: Profile =
            toml::from_str(include_str!("../../tests/fixtures/legacy_book.toml")).unwrap();
        let mut group = profile.groups.into_iter().find(Group::has_fixed_pair).unwrap();
        group.terms = vec!["main".into()];
        group.compare = Some("main".into());
        group.edges = vec![
            ["main".into(), "step1".into()],
            ["step1".into(), "step2".into()],
            ["step2".into(), "step3".into()],
        ];
        let Some(Cases::Structured(cases)) = &mut group.cases else { panic!() };
        cases[0].expected.symbol = "step3".into();
        cases[0].expected.executed = true;
        let route = s.route.as_mut().unwrap();
        route.groups = vec![group];
        let mut a: Article = serde_json::from_value(article("open", 0, &["branch"])).unwrap();
        let mut pair = route.fixed_batch_pair(&a, "main").unwrap();
        pair["stages"] = json!(["branch"]);
        a.coverage = Some(serde_json::from_value(pair).unwrap());
        let request = "核对 step1 -> step2 是否到达 step3";
        for unrelated in ["step1 step2 step30", "step2 step3", "step1 step3"] {
            assert!(experiment_branch_excerpt(cwd, &s, &a, unrelated).is_none());
        }
        let extra = experiment_branch_excerpt(cwd, &s, &a, request).unwrap();
        assert_eq!(extra.citation(), ("f1.rs", "step1", 4, 27));
        a.supporting_sources.push(extra);
        let last = experiment_branch_excerpt(cwd, &s, &a, request).unwrap();
        assert_eq!(last.citation(), ("f2.rs", "step2", 1, 2));
        a.supporting_sources.push(last);
        assert!(experiment_branch_excerpt(cwd, &s, &a, request).is_none());
        a.supporting_sources.clear();
        s.route.as_mut().unwrap().unresolved.push("step2 -> step3".into());
        assert!(experiment_branch_excerpt(cwd, &s, &a, request).is_none());
    }

    #[tokio::test]
    async fn incoming_call_requires_exact_prior_evidence_and_a_complete_definition() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups.push(Group {
            requires: None, entry: None, compare: None, experiment: None, cases: None,
            terms: vec!["main".into()], edges: vec![["step1".into(), "step2".into()]],
        });
        let mut caller = article("caller", 1, &["entry"]);
        caller["source"]["end"] = json!(3);
        let mut callee = article("callee", 2, &["result"]);
        callee["source"]["end"] = json!(3);
        let outline: Outline = serde_json::from_value(json!({
            "title":"book","promise":"goal","parts":[{"title":"part","goal":"goal","chapters":[{
                "key":"ch","title":"chapter","goal":"goal","articles":[caller,callee]
            }]}]
        })).unwrap();
        let caller = outline_articles(&outline).next().unwrap();
        let wrong = Source {
            symbol: "step2".into(), path: "f2.rs".into(), start: 10, end: 12, definition: None,
        };
        let resolve = |source: &Source, slots| requested_definition(cwd, &s, caller, source, slots);
        let corrected = resolve(&wrong, 1).unwrap();
        assert_eq!(missing_callee(cwd, &s, caller, "第 2 行 step2").unwrap(), corrected);
        assert!(missing_callee(cwd, &s, caller, "第 22 行 step2").is_none());
        // An unrelated symbol in the explanation is not a second call at line 2.
        assert_eq!(missing_callee(cwd, &s, caller, "第 2 行 step2 step3").unwrap(), corrected);
        assert_eq!(corrected.citation(), ("f2.rs", "step2", 1, 3));
        assert!(resolve(&corrected, 1).is_none());
        assert!(resolve(&wrong, 0).is_none());
        assert!(resolve(&Source { path: "f3.rs".into(), symbol: "step3".into(), ..wrong }, 1).is_none());
        let mut a = outline_articles(&outline).last().unwrap().clone();
        let find = |a: &Article, request| requested_incoming_call(cwd, &s, &outline, a, request);
        let request = "核对 step1 在第 2 行调用 step2";
        for unrelated in ["step1 step2 22", "step1 step20 2", "step1 step2"] {
            assert!(find(&a, unrelated).is_none());
        }
        let source = find(&a, request).unwrap();
        assert_eq!(source.citation(), ("f1.rs", "step1", 1, 3));
        a.supporting_sources.push(source);
        assert!(find(&a, request).is_none());
        a.supporting_sources.clear();
        a.source.end = 2;
        assert!(find(&a, request).is_none());
    }

    #[tokio::test]
    async fn requested_call_requires_an_unambiguous_adjacent_graph_edge() {
        let dir = fixture();
        let mut s: Survey = decode(&survey(dir.path(), "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups.push(Group {
            requires: None,
            entry: None,
            compare: None,
            experiment: None,
            cases: None,
            terms: vec!["main".into()],
            edges: vec![
                ["step1".into(), "step2".into()],
                ["step2".into(), "step3".into()],
            ],
        });
        let mut a: Article = serde_json::from_value(article("open", 0, &["entry"])).unwrap();
        assert!(requested_call(&s, &a, "核对 step2 → step3").is_none());
        assert!(requested_call(&s, &a, "核对 step1").is_none());
        let next = requested_call(&s, &a, "核对 step1 → step2").unwrap();
        assert_eq!(next.citation(), ("f1.rs", "step1", 2, 2));
        let request = "step1 调用 step2@f1.rs:2";
        assert!(external_call(dir.path(), &s, &a, request).is_some());
        assert!(external_call(dir.path(), &s, &a, "step1 调用 step2@f1.rs:3").is_none());
        assert!(external_call(dir.path(), &s, &a, &format!("{request} {request}")).is_none());
        a.supporting_sources.push(next);
        assert!(external_call(dir.path(), &s, &a, request).is_none());
        assert!(requested_call(&s, &a, "核对 step1 → step2").is_none());
    }

    #[tokio::test]
    async fn single_missing_definition_is_attached_to_the_verified_caller() {
        let dir = fixture();
        let cwd = dir.path();
        std::fs::write(cwd.join("f0.rs"), "fn main() { done(); } fn done() {}").unwrap();
        git(cwd, &["add", "f0.rs"]).unwrap();
        git(cwd, &["-c", "user.name=Book", "-c", "user.email=book@example.invalid",
            "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Pin call"]).unwrap();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups.clear();
        let mut first = article("open", 0, &["entry", "branch"]);
        first["question"] = json!("main 如何调用 done？");
        first["coverage"]["contrast"] = json!({"condition":"更改输入","observe":"核对结果"});
        let draft = json!({"title":"跟踪 done","promise":"跟踪 main 的流程",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[first,article("finish",9,&["state","result"])]}]}]}).to_string();
        let repair = |s: &Survey| {
            let raw = compact(s).unwrap();
            let status = verdict(check(s, &decode(&draft).unwrap()));
            gap_review(&draft, &raw, &status)?.fixed_branch_repair(cwd, &draft, &raw, &Default::default(), None)
        };
        let fixed: Outline = decode(&repair(&s).unwrap()).unwrap();
        let extra = &fixed.parts[0].chapters[0].articles[0].supporting_sources;
        assert_eq!(extra.len(), 1);
        assert_eq!(extra[0].symbol, "done");
        check(&s, &fixed).unwrap();
        s.files.get_mut("f0.rs").unwrap()["result"]["definitions"][0]["calls"] = json!([]);
        assert!(repair(&s).is_none());
    }

    #[tokio::test]
    async fn named_call_gets_a_pinned_citation_without_an_extra_article() {
        let dir = fixture();
        let cwd = dir.path();
        let mut s: Survey = decode(&survey(cwd, "").await.unwrap()).unwrap();
        s.route.as_mut().unwrap().groups.push(Group {
            requires: None, entry: None, compare: None, experiment: None, cases: None,
            terms: vec!["main".into()], edges: vec![["step8".into(), "step9".into()]],
        });
        let mut last = article("finish", 9, &["state", "result"]);
        last["question"] = json!("step8 调用 step9 时发生什么？");
        let draft = json!({"title":"跟踪请求","promise":"跟踪 main 的流程",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[article("open",0,&["entry"]),last]}]}]}).to_string();
        let normalize = |s: &Survey, raw: &str| {
            let text = normalize_outline_draft(cwd, raw, &compact(s).unwrap(), &Default::default());
            let outline: Outline = decode(&text).unwrap();
            assert_eq!(outline_articles(&outline).count(), 2);
            outline.parts[0].chapters[0].articles[1].supporting_sources.clone()
        };
        let attached = normalize(&s, &draft);
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].path, "f8.rs");
        assert_eq!((attached[0].start, attached[0].end), (2, 2));
        assert!(normalize(&s, &draft.replace("step8 ", "step80 ")).is_empty());
        s.route.as_mut().unwrap().groups[0].compare = Some("step8".into());
        assert!(normalize(&s, &draft).is_empty());
        s.route.as_mut().unwrap().groups[0].compare = None;
        s.files.get_mut("f8.rs").unwrap()["result"]["definitions"][0]["calls"] =
            json!([[2, "step9"], [3, "step9"]]);
        assert!(normalize(&s, &draft).is_empty());
    }

    #[tokio::test]
    async fn pinned_route_gaps_can_be_inserted_without_replacing_neighbors() {
        let dir = fixture();
        let cwd = dir.path();
        let raw = survey(cwd, "").await.unwrap();
        let mut s: Survey = decode(&raw).unwrap();
        assert_eq!(s.files.len(), 10);
        assert_eq!(
            s.files["f8.rs"]["result"]["definitions"][0]["calls"],
            json!([[2, "step9"]])
        );
        let explicit: Survey =
            decode(&survey(cwd, "paths=f0.rs,f1.rs -- 仅看入口").await.unwrap()).unwrap();
        assert_eq!(explicit.files.len(), 2);
        let mut first = article("open", 0, &["entry", "branch"]);
        let mut last = article("finish", 9, &["state", "result"]);
        last.as_object_mut().unwrap().remove("write_after");
        let make = |first: &Value| {
            json!({"title":"跟踪请求","promise":"跟踪 main 到 step8 的流程",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现","articles":[first,last]}]}]}).to_string()
        };
        let mut original: Outline = decode(&make(&first)).unwrap();
        let gaps = check(&s, &original).unwrap_err();
        assert!(gaps.contains("contrast") && gaps.contains("step8"));
        first["coverage"]["contrast"] =
            json!({"condition":"清空缓存后提交","observe":"观察首次加载"});
        let draft = make(&first);
        original = decode(&draft).unwrap();
        validate_outline(cwd, &s, &mut original, &Default::default()).unwrap();
        let review = gap_review(&draft, &raw, &verdict(check(&s, &original))).unwrap();
        let apply = |patch: Value| {
            review.apply(
                cwd,
                &draft,
                &raw,
                &patch.to_string(),
                &Default::default(),
                None,
            )
        };
        assert!(gap_review(&draft, &raw, "VERDICT: REJECT\n链路缺口\n过期的检查").is_none());
        assert!(
            apply(json!({"articles":[{"key":"open","title":"越权修改"}]}))
                .unwrap_err()
                .contains("未经授权")
        );
        let mut patch = json!({"articles":[],"insertions":[{"anchor":"finish","position":"before","article":article("middle",8,&["state"])}]});
        let mut extra = patch.clone();
        extra["insertions"][0]["article"] = article("unrelated", 4, &["state"]);
        assert!(apply(extra).unwrap_err().contains("未引用本轮缺失"));
        let mut prerequisite = patch.clone();
        prerequisite["insertions"][0]["prerequisite"] = json!(true);
        let linked: Outline = decode(&apply(prerequisite.clone()).unwrap()).unwrap();
        let finish = outline_articles(&linked).last().unwrap();
        assert_eq!(finish.after, ["middle"]);
        assert!(finish.writing_dependencies().is_empty());
        prerequisite["insertions"][0]["position"] = json!("after");
        assert!(apply(prerequisite).unwrap_err().contains("先修只能"));
        let snapshot = apply(patch.clone()).unwrap();
        assert!(
            decode::<Value>(&snapshot)
                .unwrap()
                .get(REVISED_ARTICLES)
                .is_none()
        );
        let revised: Outline = decode(&snapshot).unwrap();
        let articles: Vec<_> = outline_articles(&revised).collect();
        assert_eq!(articles[0], outline_articles(&original).next().unwrap());
        assert_eq!(articles[2], outline_articles(&original).last().unwrap());
        check(&s, &revised).unwrap();
        s.route.as_mut().unwrap().groups.push(Group {
            requires: None,
            entry: None,
            compare: None,
            experiment: None,
            cases: None,
            terms: vec!["step8".into()],
            edges: vec![["step8".into(), "step9".into()]],
        });
        assert!(check(&s, &revised).unwrap_err().contains("f8.rs:2"));
        // The insertion names the right function but still misses its call.
        // Validation must reject it before the workflow replaces its draft.
        let scoped = compact(&s).unwrap();
        let scoped_review = gap_review(&draft, &scoped, &verdict(check(&s, &original))).unwrap();
        let retry = |patch: &Value| {
            scoped_review.apply(
                cwd,
                &draft,
                &scoped,
                &patch.to_string(),
                &Default::default(),
                None,
            )
        };
        assert!(retry(&patch).unwrap_err().contains("f8.rs:2"));
        patch["insertions"][0]["article"]["source"]["end"] = json!(2);
        assert!(retry(&patch).is_ok());
        check(&s, &decode(&apply(patch.clone()).unwrap()).unwrap()).unwrap();
        s.route.as_mut().unwrap().groups[0].compare = Some("step8".into());
        assert!(
            check(&s, &decode(&apply(patch.clone()).unwrap()).unwrap())
                .unwrap_err()
                .contains("contrast")
        );
        patch["insertions"][0]["article"]["coverage"]["stages"] = json!(["branch"]);
        patch["insertions"][0]["article"]["coverage"]["contrast"] =
            json!({"condition":"关闭缓存后提交","observe":"观察后端响应"});
        check(&s, &decode(&apply(patch.clone()).unwrap()).unwrap()).unwrap();
        patch["insertions"][0]["article"]["after"] = json!(["finish"]);
        assert!(apply(patch.clone()).is_err());
        patch["insertions"][0]["anchor"] = json!("unlisted");
        assert!(apply(patch).unwrap_err().contains("超出修订范围"));
    }
}
