//! Compare two concrete input vectors, never the truth of an entire range.
//! Keep the counterfactual separate from the unmodified entry point.
use super::*;

#[derive(Default, Serialize)]
pub(super) struct Trace {
    #[serde(skip)]
    replace: Option<(String, Locals)>,
    #[serde(skip)]
    forward: Option<(String, Vec<String>)>,
    #[serde(skip)]
    parameters: BTreeMap<String, Vec<String>>,
    inputs: BTreeMap<String, Locals>,
    branches: BTreeMap<usize, (String, bool)>,
    pub(super) returns: BTreeMap<String, usize>,
}

impl Trace {
    pub(super) fn forward(&mut self, caller: &str, args: &[Node<'_>], raw: &str) -> Option<()> {
        if self.forward.is_some() || args.iter().any(|a| a.kind() != "identifier") {
            return None;
        }
        self.forward = Some((
            caller.to_owned(),
            args.iter()
                .map(|a| raw[a.byte_range()].to_owned())
                .collect(),
        ));
        Some(())
    }

    pub(super) fn argument(&mut self, name: &str, key: &str, value: i32) -> i32 {
        self.parameters
            .entry(name.into())
            .or_default()
            .push(key.into());
        self.replace
            .as_ref()
            .filter(|(target, _)| target == name)
            .and_then(|(_, values)| values.get(key))
            .copied()
            .unwrap_or(value)
    }

    pub(super) fn enter(&mut self, name: &str, values: &Locals) -> Option<()> {
        // A second invocation would need a call-site identity instead of a name.
        if self.inputs.contains_key(name) {
            return None;
        }
        self.inputs.insert(name.into(), values.clone());
        Some(())
    }

    pub(super) fn branch(&mut self, name: &str, line: usize, taken: bool) -> Option<()> {
        self.branches
            .insert(line, (name.into(), taken))
            .is_none()
            .then_some(())
    }
}

#[derive(Serialize)]
pub(in crate::code2book) struct Comparison {
    path: String,
    entry: String,
    original: Trace,
    hypothetical_input_at: String,
    hypothetical: Trace,
    changed_branches: BTreeSet<usize>,
    original_only_returns: BTreeSet<usize>,
    hypothetical_only_returns: BTreeSet<usize>,
}

// Read only a complete leading list of assignments. Never extract a value
// from a comparison, an arithmetic expression or a later explanation.
fn bindings(condition: &str) -> Option<Locals> {
    let head = condition.split(['，', '；', '。']).next()?.trim();
    let head = head.strip_prefix("传入").unwrap_or(head).trim();
    let mut args = Locals::new();
    for pair in head.split(['、', ',']) {
        let (key, value) = pair.split_once('=')?;
        let key = key.trim();
        let value = value.trim();
        let value = match value.split_once("（或") {
            Some((example, note)) if note.ends_with('）') => example.trim(),
            _ => value,
        };
        if !identifier(key) || args.insert(key.into(), literal(value)?).is_some() {
            return None;
        }
    }
    Some(args)
}

fn run(m: &Material, entry: &str, replace: Option<(String, Locals)>) -> Option<Trace> {
    let mut proof = Proof {
        material: m,
        remaining: 6,
        exits: Vec::new(),
        trace: Some(Trace {
            replace,
            ..Trace::default()
        }),
    };
    proof.call(entry, &[], Some(&m.source_path))?;
    proof.trace
}

pub(in crate::code2book) fn derive(m: &Material) -> Option<Comparison> {
    let [root] = m.upstream_sources.as_slice() else {
        return None;
    };
    let coverage = m.coverage.as_ref()?;
    let original_args = bindings(&coverage.condition)?;
    let alternate = bindings(&coverage.contrast.as_ref()?.condition)?;
    if original_args == alternate || original_args.keys().ne(alternate.keys()) {
        return None;
    }
    let entry = &root.source.symbol;
    let original = run(m, entry, None)?;
    if original.inputs.get(&m.symbol)? != &original_args {
        return None;
    }
    // Substitute the direct callee's parameter values, never mutate source
    // or the leaf in isolation. Recheck the values that reach the leaf.
    let (target, actuals) = original.forward.as_ref()?;
    let formals = original.parameters.get(&m.symbol)?;
    let parent = original.inputs.get(target)?;
    let mut replacements = Locals::new();
    for (param, arg) in formals.iter().zip(actuals) {
        if parent.get(arg)? != original_args.get(param)?
            || replacements
                .insert(arg.clone(), *alternate.get(param)?)
                .is_some()
        {
            return None;
        }
    }
    let hypothetical = run(m, entry, Some((target.clone(), replacements)))?;
    if hypothetical.inputs.get(&m.symbol)? != &alternate
        || hypothetical.inputs.keys().ne(original.inputs.keys())
    {
        return None;
    }
    let changed_branches = original
        .branches
        .iter()
        .filter_map(|(&line, (name, before))| {
            let (other, after) = hypothetical.branches.get(&line)?;
            (name == other && before != after).then_some(line)
        })
        .collect();
    let exits = |trace: &Trace| trace.returns.values().copied().collect::<BTreeSet<_>>();
    let (before, after) = (exits(&original), exits(&hypothetical));
    Some(Comparison {
        original_only_returns: &before - &after,
        hypothetical_only_returns: &after - &before,
        path: m.source_path.clone(),
        entry: entry.clone(),
        hypothetical_input_at: target.clone(),
        original,
        hypothetical,
        changed_branches,
    })
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    if !text.contains("分支") || !text.contains(['只', '仅']) {
        return None;
    }
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r"^(?:两组输入|两条路径|两种情况)(?:只|仅|只会|仅会)改变(.+?)的分支(?:走向|结果)?(?:，.*)?$"
    ).unwrap()
    });
    static SITE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^([a-zA-Z_][a-zA-Z_0-9]*)\s*第\s*([0-9]+)\s*行$").unwrap()
    });
    text.split(['。', '；', ';', '\n']).find_map(|sentence| {
        if sentence.contains(['?', '？', '“', '”']) {
            return None;
        }
        let hit = CLAIM.captures(sentence.trim())?;
        let comparison = derive(m)?;
        let mut claimed = BTreeSet::new();
        for site in hit[1].split(['和', '与', '、']) {
            let parts = SITE.captures(site.trim())?;
            let line = parts[2].parse::<usize>().ok()?;
            if comparison.original.branches.get(&line)?.0 != parts[1] {
                return None;
            }
            claimed.insert(line);
        }
        let missing: Vec<_> = comparison
            .changed_branches
            .difference(&claimed)
            .map(|line| {
                let (name, before) = &comparison.original.branches[line];
                let after = comparison.hypothetical.branches[line].1;
                format!("{name} 第 {line} 行由 {before} 变为 {after}")
            })
            .collect();
        let mut differences = missing;
        if sentence.contains("其余行")
            && sentence.contains("照常执行")
            && !comparison.original_only_returns.is_empty()
        {
            let lines = |rows: &BTreeSet<usize>| {
                rows.iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join("、")
            };
            differences.push(format!(
                "仅原输入执行第 {} 行的返回语句，仅对照输入执行第 {} 行的返回语句",
                lines(&comparison.original_only_returns),
                lines(&comparison.hypothetical_only_returns)
            ));
        }
        (!differences.is_empty()).then(|| {
            format!(
                "按固定源码 {} 推演，替换 {} 的输入后，{}。请核对分支变化。",
                comparison.path,
                comparison.hypothetical_input_at,
                differences.join("，")
            )
        })
    })
}
