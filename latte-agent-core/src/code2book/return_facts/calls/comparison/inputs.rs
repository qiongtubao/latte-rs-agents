//! Translate reviewed examples at the outline boundary. Argument order is
//! defined by the pinned function, never by the order of a JSON object.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::code2book) struct Inputs {
    pub(super) original: Locals,
    pub(super) contrast: Locals,
    pub(super) independent: bool,
    binding: String,
}

impl Inputs {
    fn binding(&self, revision: &str, article: &Article) -> Result<String, String> {
        let coverage = article.coverage.as_ref().ok_or("缺少对照用例")?;
        let contrast = coverage.contrast.as_ref().ok_or("缺少对照条件")?;
        let text = compact(&(
            "comparison-v1",
            revision,
            &article.key,
            &article.source,
            &coverage.condition,
            &contrast.condition,
            self.independent,
            &self.original,
            &self.contrast,
        ))?;
        Ok(publication::sha256(text.as_bytes()))
    }

    pub(in crate::code2book) fn verify(
        &self,
        revision: &str,
        article: &Article,
    ) -> Result<(), String> {
        if self.binding(revision, article)? != self.binding {
            return Err(format!(
                "文章 {} 的对照参数与固定版本或已审阅条件不符，请重新生成大纲",
                article.key
            ));
        }
        Ok(())
    }

    pub(in crate::code2book) fn from_reviewed(
        article: &Article,
        m: &Material,
    ) -> Result<Option<Self>, String> {
        let Some(mut pair) = Self::parse(m).or_else(|| Self::probe(m)) else {
            return Ok(None);
        };
        pair.binding = pair.binding(&m.revision, article)?;
        Ok(Some(pair))
    }

    pub(super) fn parse(m: &Material) -> Option<Self> {
        let coverage = m.coverage.as_ref()?;
        let contrast = coverage.contrast.as_ref()?;
        let names = parameters(m)?;
        let original = bindings(&coverage.condition, &m.symbol, &names)?;
        let contrast = bindings(&contrast.condition, &m.symbol, &names)?;
        (original != contrast).then_some(Self {
            original,
            contrast,
            independent: false,
            binding: String::new(),
        })
    }

    // These examples are independent of the intended experiment. Only
    // retain pairs differing in one input with opposite observed guard values.
    pub(in crate::code2book) fn probe(m: &Material) -> Option<Self> {
        let coverage = m.coverage.as_ref()?;
        let contrast = coverage.contrast.as_ref()?;
        if coverage.case_id.is_some()
            || contrast.case_id.is_some()
            || !coverage.stages.iter().any(|s| s == "branch")
        {
            return None;
        }
        let names = parameters(m)?;
        if names.len() > 2 {
            return None;
        }
        let helpers = local_helpers(m);
        let mut seen: Vec<(Locals, Trace)> = Vec::new();
        // Bound the search to four scalar values per parameter. The AST
        // evaluator independently bounds expression depth and nested calls.
        let values = [1, 2, 0, -1];
        for i in 0..values.len().pow(names.len() as u32) {
            let args: Locals = names
                .iter()
                .enumerate()
                .map(|(pos, name)| {
                    (
                        name.to_string(),
                        values[(i / values.len().pow(pos as u32)) % values.len()],
                    )
                })
                .collect();
            let Some((trace, _)) = evaluate(m, &helpers, &names, &args) else {
                continue;
            };
            for (prev, before) in &seen {
                if prev
                    .iter()
                    .filter(|(k, v)| args.get(*k) != Some(*v))
                    .count()
                    != 1
                {
                    continue;
                }
                if trace.branches.iter().any(|(line, (name, outcome))| {
                    name == &m.symbol
                        && before
                            .branches
                            .get(line)
                            .is_some_and(|(other, prior)| other == name && prior != outcome)
                }) {
                    return Some(Self {
                        original: prev.clone(),
                        contrast: args,
                        independent: true,
                        binding: String::new(),
                    });
                }
            }
            seen.push((args, trace));
        }
        None
    }

    pub(in crate::code2book) fn examples_for(m: &Material) -> Option<Value> {
        match &m.comparison_inputs {
            Some(pair) => pair.examples(m),
            None => Self::parse(m).or_else(|| Self::probe(m))?.examples(m),
        }
    }

    pub(in crate::code2book) fn examples(&self, m: &Material) -> Option<Value> {
        let names = parameters(m)?;
        let helpers = local_helpers(m);
        let show = |args: &Locals| {
            let (trace, result) = evaluate(m, &helpers, &names, args)?;
            Some(
                json!({"args":args,"return":result,"branches":trace.branches,"return_lines":trace.returns}),
            )
        };
        Some(
            json!({"symbol":m.symbol,"path":m.source_path,"source":if self.independent {"independent_ast_examples"}else{"reviewed_inputs"},
            "examples":[show(&self.original)?,show(&self.contrast)?]}),
        )
    }
}

// Never fill a partial or ambiguous citation with a different definition.
// Only the engine's same-file call context is eligible for local examples.
fn local_helpers(m: &Material) -> Vec<SupportingEvidence> {
    m.local_call_context
        .iter()
        .filter_map(|row| {
            let def: SupportingEvidence =
                serde_json::from_value(row.get("definition")?.clone()).ok()?;
            let source = &def.source;
            (source.path == m.source_path
                && source.symbol != m.symbol
                && row["via"] == source.symbol
                && !m
                    .supporting_evidence
                    .iter()
                    .chain(&m.upstream_sources)
                    .any(|e| e.source.symbol == source.symbol))
            .then_some(def)
        })
        .collect()
}

fn evaluate(
    m: &Material,
    helpers: &[SupportingEvidence],
    names: &[String],
    args: &Locals,
) -> Option<(Trace, i32)> {
    if names.len() != args.len() {
        return None;
    }
    let ordered = names
        .iter()
        .map(|name| args.get(name).copied())
        .collect::<Option<Vec<_>>>()?;
    let mut proof = Proof {
        material: m,
        helpers,
        remaining: 6,
        trace: Some(Trace::default()),
        exits: Vec::new(),
    };
    let result = proof.call(&m.symbol, &ordered, Some(&m.source_path))?;
    let trace = proof.trace?;
    if trace.inputs.get(&m.symbol)? != args {
        return None;
    }
    Some((trace, result))
}

fn parameters(m: &Material) -> Option<Vec<String>> {
    if graph_language(&m.source_path).ok()? != "c" {
        return None;
    }
    let raw = m.code.join("\n");
    let tree = parse_c(&raw)?;
    let function = definition(&tree, &raw, &m.symbol)?;
    let mut names = Vec::new();
    for param in argument_paths::parameters(function)? {
        let id = param.child_by_field_name("declarator")?;
        let ty = &raw[param.child_by_field_name("type")?.byte_range()];
        let name = &raw[id.byte_range()];
        if id.kind() != "identifier"
            || !identifier(name)
            || !matches!(ty, "int" | "bool" | "_Bool")
            || names.iter().any(|n| n == name)
        {
            return None;
        }
        names.push(name.to_string());
    }
    if names.is_empty() {
        return None;
    }
    Some(names)
}

// Read only the leading input clause. A range, partial assignment, extra
// argument or arithmetic expression cannot supply a missing concrete value.
fn bindings(condition: &str, symbol: &str, names: &[String]) -> Option<Locals> {
    let head = condition.split(['，', '；', '。']).next()?.trim();
    let candidate = head.strip_prefix("调用").unwrap_or(head).trim();
    if let Some(list) = candidate
        .strip_prefix(symbol)
        .and_then(|s| s.trim().strip_prefix('('))
        .and_then(|s| s.strip_suffix(')'))
    {
        let values = list
            .split(',')
            .map(|s| literal(s.trim()))
            .collect::<Option<Vec<_>>>()?;
        if values.len() != names.len() {
            return None;
        }
        return Some(
            names
                .iter()
                .map(|name| name.to_string())
                .zip(values)
                .collect(),
        );
    }
    // A named input list may be qualified by its callee. Consume the
    // entire clause so a caller's arguments cannot be assigned to a helper.
    let head = if let Some(clause) = head.strip_prefix('以') {
        let (args, callee) = clause.split_once("调用")?;
        if callee.trim() != symbol {
            return None;
        }
        args.trim()
    } else {
        head.strip_prefix("传入").unwrap_or(head).trim()
    };
    let mut args = Locals::new();
    for pair in head.split(['、', ',']) {
        let (key, value) = pair.split_once('=')?;
        let key = key.trim();
        let value = value.trim();
        let value = match value.split_once("（或") {
            Some((example, note)) if note.ends_with('）') => example.trim(),
            _ => value,
        };
        if !names.iter().any(|n| n == key) || args.insert(key.into(), literal(value)?).is_some() {
            return None;
        }
    }
    (args.len() == names.len()).then_some(args)
}

#[test]
fn qualified_assignments_require_the_exact_callee_and_complete_inputs() {
    let names = ["width".to_owned(), "height".to_owned()];
    let parse = |s| bindings(s, "area", &names);
    let args = parse("以 height=13、width=12 调用 area，观察结果").unwrap();
    assert_eq!(args["width"], 12);
    assert_eq!(args["height"], 13);
    for invalid in [
        "以 width=12、height=13 调用 area_checked",
        "以 width=12、height=13 调用 area(1,2)",
        "以 width=12、height=13 调用 area 或其他函数",
        "以 width=12 调用 area",
        "以 width=12、height>13 调用 area",
    ] {
        assert!(parse(invalid).is_none(), "{invalid}");
    }
}
