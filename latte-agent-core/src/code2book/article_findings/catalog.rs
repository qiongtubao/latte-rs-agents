//! Review-only handles. Never persist an ordinal or resolve against the
//! working tree. Receipts carry the full binding for checkpoint replay.
use super::*;

pub(super) const PREFIX: &str = "证据@";

struct Entry {
    root: &'static str,
    label: String,
    digest: String,
    call_lines: Option<std::ops::RangeInclusive<u64>>,
    generated_targets: CalculationTargets,
}

// Keep legacy start-line bindings. Extend them only with a matching
// standalone invocation from the pinned function, inside the excerpt.
pub(in crate::code2book) fn call_lines(
    m: &Value,
    entry: &Value,
) -> Option<std::ops::RangeInclusive<u64>> {
    direct_lines(m, entry).or_else(|| forwarded_lines(m, entry).map(|(line, _)| line..=line))
}

// Only an unbroken chain of pinned return calls may inherit the visible
// caller's row. Include every intermediate definition in the replay receipt.
fn forwarded_lines<'a>(m: &'a Value, mut child: &'a Value) -> Option<(u64, Vec<&'a Value>)> {
    let path = m["source_path"].as_str()?;
    if !path.ends_with(".c") {
        return None;
    }
    let entries = m["local_call_context"].as_array()?;
    let mut parents = Vec::new();
    for _ in 0..planning::MAX_FORWARDERS {
        let target = child["via"].as_str()?;
        let source = &child["definition"]["source"];
        if child["standalone"] == true || child["call_path"] != path
            || source["path"] != path || source["symbol"] != target || !identifier(target)
        {
            return None;
        }
        let line = child["call_line"].as_u64()?;
        let mut owners = entries.iter().filter(|parent| {
            let def = &parent["definition"]["source"];
            def["path"] == path && def["start"].as_u64().is_some_and(|s| s <= line)
                && def["end"].as_u64().is_some_and(|e| line <= e)
        });
        let parent = owners.next()?;
        if owners.next().is_some() || parent["standalone"] == true || parents.contains(&parent) {
            return None;
        }
        let def = &parent["definition"];
        let owner = parent["via"].as_str()?;
        if owner == target || def["source"]["symbol"] != owner { return None; }
        let start = def["source"]["start"].as_u64()?;
        let code = def["code"].as_array()?;
        if code.len() as u64 != def["source"]["end"].as_u64()?.checked_sub(start)?.checked_add(1)? {
            return None;
        }
        let raw = code.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?.join("\n");
        planning::forwards_at(&raw, owner, line - start, target)?;
        parents.push(parent);
        if let Some(rows) = direct_lines(m, parent) {
            return Some((*rows.start(), parents));
        }
        child = parent;
    }
    None
}

fn direct_lines(m: &Value, entry: &Value) -> Option<std::ops::RangeInclusive<u64>> {
    if entry["call_path"].as_str()? != m["source_path"].as_str()? {
        return None;
    }
    let line = entry["call_line"].as_u64()?;
    if entry["standalone"] != true {
        // The graph resolver also collects helpers inside the callee.
        // Bind only a resolved call on its own visible source row.
        let name = entry["via"].as_str()?;
        let def = &entry["definition"]["source"];
        let offset = line.checked_sub(m["start_line"].as_u64()?)?;
        let row = m["code"].get(usize::try_from(offset).ok()?)?.as_str()?;
        if !identifier(name)
            || def["symbol"].as_str()? != name
            || def["path"] != m["source_path"]
            || !row.match_indices(name).any(|(i, _)| {
                !row[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                    && row[i + name.len()..].trim_start().starts_with('(')
            })
        {
            return None;
        }
        return Some(line..=line);
    }
    let end = (|| {
        let start = m["start_line"].as_u64()?;
        let rows = m["code"].as_array()?.len() as u64;
        let guide = &m["calculation_steps"][0];
        let site = &guide["definition"]["paths"][line.to_string()];
        let end = site["end"].as_u64()?;
        (guide["function"].as_str()? == m["symbol"].as_str()?
            && site["callee"].as_str()? == entry["via"].as_str()?
            && site["returns"] == false
            && start <= line
            && line < end
            && end < start.checked_add(rows)?)
        .then_some(end)
    })()
    .unwrap_or(line);
    Some(line..=end)
}

#[derive(Default)]
struct CalculationTargets {
    fields: Vec<String>,
    calls: Vec<String>,
}

// Rebuild the dependency from the same material used by the generator.
// Never trust projected review IDs or a target list supplied in the draft.
fn calculation_targets(m: &Value) -> CalculationTargets {
    if m["calculation_steps"][0]["definition"]["decisions"][0]["assignment"]["null_exit"]
        .as_array()
        .is_none_or(Vec::is_empty)
    {
        return CalculationTargets::default();
    }
    Material::deserialize(m)
        .map(|material| {
            let mut targets = CalculationTargets {
                fields: article_batches::GeneratedTerms::calculation_targets(&material),
                calls: Vec::new(),
            };
            if let Some(order) = calculation_steps::context::ordered_term(&material) {
                targets.calls.extend(order.calls.map(str::to_owned));
                targets.fields.push("recap".to_owned());
            }
            targets
        })
        .unwrap_or_default()
}

// A glossary label may include an exact source symbol in parentheses.
// Only resolve explicit call names from the verified order, never prose,
// partial identifiers or a different calculation guide.
impl CalculationTargets {
    fn allows(&self, target: &str) -> bool {
        if self.fields.iter().any(|key| key == target) {
            return true;
        }
        let Some(label) = target.strip_prefix("terms.") else {
            return false;
        };
        let symbol = [('（', '）'), ('(', ')')]
            .into_iter()
            .find_map(|(open, close)| label.strip_suffix(close)?.split_once(open))
            .filter(|(title, _)| {
                !title.trim().is_empty() && !title.contains(['（', '）', '(', ')', '.'])
            })
            .map_or(label, |(_, symbol)| symbol);
        self.calls.iter().any(|name| name == symbol)
    }
}

pub(super) fn generated_calculation<'a>(m: &'a Value, target: &str) -> Option<&'a Value> {
    calculation_targets(m).allows(target)
        .then(|| &m["calculation_steps"][0])
}

// Review-only labels. A hop records a site in its own file, while the
// next hop names the callee and records a different site in its body.
// Leave the material used for evidence hashes and publication untouched.
pub(in crate::code2book) fn label_call_sites(view: &mut Value) {
    let Some(guides) = view.get_mut("calculation_steps").and_then(Value::as_array_mut) else { return };
    for guide in guides {
        let Some(decisions) = guide.pointer_mut("/definition/decisions").and_then(Value::as_array_mut) else {
            continue;
        };
        for decision in decisions {
            let Some(chain) = decision.pointer_mut("/assignment/null_exit").and_then(Value::as_array_mut) else {
                continue;
            };
            for i in 1..chain.len() {
                let (prior, next) = chain.split_at_mut(i);
                let hop = &mut prior[i - 1];
                if let (Some(symbol), Some(site), Some(exit)) = (
                    next[0]["symbol"].as_str(), hop["line"].as_u64(), hop["returned"].as_u64()
                ) {
                    hop["call_site"] = json!({"callee":symbol,"call_line":site,"return_line":exit});
                }
            }
        }
    }
}

fn entries(m: &Value) -> Vec<Entry> {
    let Some(rev) = m["revision"].as_str().filter(|s| !s.is_empty()) else {
        return vec![];
    };
    let mut list = Vec::new();
    let mut add = |root: &'static str, label: String, value: &Value| {
        if list.len() >= 64
            || value.is_null()
            || label.len() > 120
            || label.contains(['「', '」', '\n', '\r', '|', ','])
        {
            return;
        }
        let mut input = json!([
            rev,
            m["source_path"],
            m["symbol"],
            m["start_line"],
            m["calculation_origins"]["path"],
            label,
            value
        ]);
        let mut call_lines = None;
        if root == "local_call_context" {
            call_lines = direct_lines(m, value).or_else(|| {
                let (line, parents) = forwarded_lines(m, value)?;
                input.as_array_mut()?.push(json!(parents));
                Some(line..=line)
            });
        }
        list.push(Entry {
            generated_targets: if label == "calculation_steps[0]" {
                calculation_targets(m)
            } else {
                CalculationTargets::default()
            },
            root,
            label,
            digest: publication::sha256(input.to_string().as_bytes()),
            call_lines,
        });
    };
    if let Some(start) = m["start_line"].as_u64() {
        for (i, row) in m["code"]
            .as_array()
            .into_iter()
            .flatten()
            .take(24)
            .enumerate()
        {
            if row.as_str().is_some_and(|s| s.trim().chars().count() >= 4) {
                if let Some(n) = start.checked_add(i as u64) {
                    add("code", format!("code:L{n}"), row);
                }
            }
        }
    }
    for (field, key) in [
        ("condition", "coverage.condition"),
        ("observe", "coverage.observe"),
    ] {
        let value = &m["coverage"][field];
        if value.as_str().is_some_and(|text| !text.trim().is_empty()) {
            add(key, key.into(), value);
        }
    }
    for key in ["primary_request", "sample_selection"] {
        if m[key].is_object() {
            add(key, key.into(), &m[key]);
        }
    }
    let origin = "calculation_origins";
    let facts = &m[origin];
    for key in ["field_access", "producers"] {
        if let Some(items) = facts[key].as_object() {
            for (name, item) in items.iter().take(8) {
                if (item.is_object() || item.is_array()) && identifier(name) {
                    add(origin, format!("{origin}.{key}.{name}"), item);
                }
            }
        }
    }
    for key in [
        "member_writes",
        "decrement_bounds",
        "address_calls",
        "branch_updates",
    ] {
        for (i, item) in facts[key]
            .as_array()
            .into_iter()
            .flatten()
            .take(8)
            .enumerate()
        {
            if item.is_object() {
                add(origin, format!("{origin}.{key}[{i}]"), item);
            }
        }
    }
    for key in ["branch_prediction", "boundary_cases"] {
        if m[key].is_object() {
            add(key, key.into(), &m[key]);
        }
    }
    for key in ["boundary", "result_bound", "left", "right"] {
        let item = &m["calculation_evidence"][key];
        if item.is_string() {
            add(
                "calculation_evidence",
                format!("calculation_evidence.{key}"),
                item,
            );
        }
    }
    for key in [
        "local_call_context",
        "field_evidence",
        "calculation_steps",
        "supporting_evidence",
        "prerequisite_calls",
        "upstream_sources",
    ] {
        for (i, item) in m[key].as_array().into_iter().flatten().take(8).enumerate() {
            if item.is_object() {
                add(key, format!("{key}[{i}]"), item);
            }
        }
    }
    // A changed statement retires only its own review handle.
    for key in ["shared_returns", "shared_writes", "entry_writes"] {
        for (line, statement) in m[key].as_object().into_iter().flatten() {
            if line.parse::<usize>().is_ok() && statement.is_object() {
                add(key, format!("{key}:L{line}"), statement);
            }
        }
    }
    // Keep ordinals out of the evidence identity. Recompute the same markers
    // used by both renderers instead of trusting a supplied argument_refs map.
    if m["argument_paths"].is_object() {
        if let Ok(material) = Material::deserialize(m) {
            for reference in argument_paths::references::catalog(&material).keys() {
                add("argument_refs", format!("argument_refs:{reference}"), &json!(reference));
            }
        }
    }
    list
}

impl Entry {
    fn id(&self) -> String {
        format!("@{}", &self.digest[..10])
    }
    fn global(&self) -> bool {
        matches!(self.root, "code" | "supporting_evidence")
    }

    fn allows(&self, m: &Value, target: &str) -> bool {
        let root = target.split('.').next().unwrap_or_default();
        if self.root == "argument_refs" && !matches!(target, "explanation" | "example_reason") {
            return false;
        }
        self.global()
            || self.generated_targets.allows(target)
            || self
                .call_lines
                .clone()
                .is_some_and(|mut lines| lines.any(|line| target == format!("notes.{line}")))
            || m["article_contract"]["evidence"][root]
                .as_array()
                .is_some_and(|keys| keys.iter().any(|key| key == self.root))
    }
}

// Use the same target lookup for the initial review and dispute resolution.
// Global handles are listed once, never duplicated inside a field's options.
fn options(list: &[Entry], m: &Value, target: &str) -> Value {
    Value::Object(
        list.iter()
            .filter(|e| !e.global() && e.allows(m, target))
            .map(|e| (e.id(), json!(e.label)))
            .collect(),
    )
}

// Bind the target and its complete citation list in one schema branch.
// Group fields with identical permissions, notably individual glossary keys.
// The decoder still checks uniqueness, quote provenance and the full digest.
pub(super) fn citation_branches(m: &Value, targets: &Value) -> Option<Value> {
    let list = entries(m);
    let glossary = targets.as_array()?.iter().any(|key| key == "terms");
    if !glossary && list.iter().all(Entry::global) {
        return None;
    }
    let mut groups = BTreeMap::<(bool, Vec<&str>), Vec<&str>>::new();
    for target in targets.as_array()? {
        let target = target.as_str()?;
        let ids = list.iter().filter(|e| e.allows(m, target))
            .map(|e| &e.digest[..10]).collect();
        groups.entry((target == "terms", ids)).or_default().push(target);
    }
    if !glossary && groups.len() == 1 && groups.keys().next()?.1.len() == list.len() {
        return None;
    }
    let branches = groups.into_iter().map(|((dictionary, ids), fields)| {
        // Literal quotations remain available, including multiline excerpts.
        // Never allow a leading space to turn a handle into a quotation.
        let pattern = if ids.is_empty() {
            r"^\s*[^@\s]".into()
        } else {
            format!(r"^(?:\s*[^@\s]|(?:\s*@(?:{})\s*(?:,|$)){{1,6}}\s*$)", ids.join("|"))
        };
        let mut properties = json!({"target":{"enum":fields}, "evidence":{"pattern":pattern}});
        if dictionary {
            properties["kind"] = json!({"enum":["GAP"]});
            properties["quote"] = json!({"enum":[""]});
        }
        json!({"properties":properties})
    }).collect::<Vec<_>>();
    (!branches.is_empty()).then(|| Value::Array(branches))
}

pub(super) fn scoped_options(m: &Value, target: &str) -> Value {
    options(&entries(m), m, target)
}

pub(in crate::code2book) fn review_view(m: &Value, scope: Option<&[&str]>) -> Value {
    let list = entries(m);
    let common: BTreeMap<_, _> = list
        .iter()
        .filter(|e| e.global())
        .map(|e| (e.id(), &e.label))
        .collect();
    let targets: BTreeSet<String> = match scope {
        Some(fields) => fields.iter().map(|key| (*key).to_owned()).collect(),
        None => m["article_contract"]["evidence"]
            .as_object()
            .into_iter()
            .flat_map(|fields| fields.keys().cloned())
            .chain(
                list.iter()
                    .flat_map(|e| {
                        let targets = &e.generated_targets;
                        targets.fields.iter().cloned().chain(
                            targets.calls.iter().map(|name| format!("terms.{name}"))
                        )
                    }),
            )
            .chain(
                list.iter()
                    .flat_map(|e| e.call_lines.clone().into_iter().flatten())
                    .map(|line| format!("notes.{line}")),
            )
            .collect(),
    };
    let mut by_target = BTreeMap::new();
    for target in targets {
        let ids = options(&list, m, &target);
        if ids.as_object().is_some_and(|ids| !ids.is_empty()) {
            by_target.insert(target, ids);
        }
    }
    let mut result = json!({});
    if !common.is_empty() {
        let rows: BTreeMap<u64, _> = common
            .iter()
            .filter_map(|(id, label)| Some((label.strip_prefix("code:L")?.parse().ok()?, id.as_str())))
            .collect();
        for ((start, kind), (end, site)) in literal::ranges(m) {
            if end - start >= 6 {
                continue;
            }
            // Never advertise a partial expression when a row is absent
            // from the bounded evidence catalog.
            let ids = (start..=end).map(|n| rows.get(&n).copied()).collect::<Option<Vec<_>>>();
            if let Some(ids) = ids {
                result["literal_gaps"][ids.join(",")][kind] = json!(site.text());
            }
        }
        result["common"] = json!(common);
    }
    if !by_target.is_empty() {
        for entry in list.iter().filter(|e| e.root == "argument_refs") {
            let id = entry.id();
            if by_target.values().any(|ids| ids.get(&id).is_some()) {
                result["literal_gaps"][&id][literal::ARGUMENT] = json!(entry.label.trim_start_matches("argument_refs:"));
            }
        }
        result["by_target"] = json!(by_target);
    }
    result
}

#[cfg(test)]
pub(in crate::code2book) fn view(m: &Value) -> Value {
    let groups = review_view(m, None);
    let mut all = groups["common"].as_object().cloned().unwrap_or_default();
    for ids in groups["by_target"]
        .as_object()
        .into_iter()
        .flat_map(|v| v.values())
    {
        all.extend(ids.as_object().unwrap().clone());
    }
    Value::Object(all)
}

pub(super) enum ReferenceError {
    Unknown(usize),
    InvalidSet,
    OutsideScope(Vec<String>),
}

pub(super) fn resolve(m: &Value, target: &str, ids: &str) -> Result<String, ReferenceError> {
    let catalog = entries(m);
    let mut seen = BTreeSet::new();
    let mut labels = vec![];
    let mut hashes = vec![];
    let mut outside = vec![];
    for (i, id) in ids.split(',').map(str::trim).enumerate() {
        if !seen.insert(id) || seen.len() > 6 {
            return Err(ReferenceError::InvalidSet);
        }
        let mut matches = catalog.iter().filter(|e| e.id() == id);
        let entry = matches.next().ok_or(ReferenceError::Unknown(i))?;
        if matches.next().is_some() {
            return Err(ReferenceError::InvalidSet);
        }
        if !entry.allows(m, target) {
            outside.push(entry.id());
        }
        labels.push(format!("{id}={}", entry.label));
        hashes.push(&entry.digest);
    }
    // Never strip a bad member and grant an edit on the remaining subset.
    if !outside.is_empty() {
        return Err(ReferenceError::OutsideScope(outside));
    }
    let digest = publication::sha256(json!([target, hashes]).to_string().as_bytes());
    Ok(format!("{PREFIX}{} {digest}", labels.join(",")))
}

// Optional suggestions can cite the same short handles as blocking findings.
// Resolve them as one set against the current field, never against a saved
// projection. Repeated mentions of one handle have the same dependency.
pub(in crate::code2book) fn advisory_binding(
    m: &Value,
    target: &str,
    text: &str,
) -> Result<Option<String>, String> {
    if !text.contains('@') {
        return Ok(None);
    }
    static HANDLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"@[a-zA-Z0-9_]+").unwrap()
    });
    let ids: BTreeSet<_> = HANDLE.find_iter(text).map(|id| id.as_str()).collect();
    if ids.is_empty() {
        return Ok(None);
    }
    let ids = ids.into_iter().collect::<Vec<_>>().join(",");
    resolve(m, target, &ids).map(Some).map_err(|error| match error {
        ReferenceError::OutsideScope(_) => format!("建议引用超出 {target} 的证据范围，请人工核对"),
        _ => "建议引用的证据编号无效或过期，请人工核对".to_owned(),
    })
}

pub(in crate::code2book) fn bind(m: &Value, target: &str, ids: &str) -> Option<String> {
    resolve(m, target, ids).ok()
}

pub(super) fn verify(m: &Value, target: &str, anchor: &str) -> bool {
    verified_ids(m, target, anchor).is_some()
}

pub(super) fn verified_ids(m: &Value, target: &str, anchor: &str) -> Option<String> {
    let (refs, _) = anchor.strip_prefix(PREFIX)?.split_once(' ')?;
    let ids = refs
        .split(',')
        .map(|s| s.split('=').next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(",");
    (bind(m, target, &ids).as_deref() == Some(anchor)).then_some(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output_material() -> Value {
        let mut m: Value = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m["question"] = json!("如何判断 ready 的值？");
        m["coverage"] = json!({"condition":"设置输入后调用加载操作","observe":"观察 ready 与返回路径","stages":["state"]});
        m["code"] = json!(["value = load(&ready);", "if (ready == false) return NULL;"]);
        m["calculation_steps"] = json!([{"function":"alloc","steps":[],"definition":{
            "start":40,"end":45,"returns":[43],"decisions":[{
                "callee":"load","call_line":42,"flag":"ready","guard_line":43,
                "equals":false,"return_line":43,"returned":"NULL",
                "assignment":{"result":"value","end":42,"position":1,"null_exit":[
                    {"path":"load.c","symbol":"load","line":5,"returned":5,"parameter":"ok",
                     "prior_call":{"symbol":"prepare_data","line":4,"shared":"bin","last_arg":"count"}},
                    {"path":"read.c","symbol":"read_data","line":12,"returned":13,"parameter":"ok",
                     "other_exits":[{"line":8,"value":true,"returned":9,"result":"item"}]}
                ]}
            }]
        }},{"function":"unrelated","steps":[]}]);
        m
    }

    #[test]
    fn shared_return_handles_follow_the_pinned_line_and_field_scope() {
        let mut m = output_material();
        m["shared_returns"] = json!({"51":{"lesson":"failure","expression":"ENOMEM"},
            "55":{"lesson":"bad-input","expression":"EINVAL"}});
        m["article_contract"] = json!({"evidence":{"recap":["shared_returns"]}});
        let id = entries(&m).into_iter().find(|e| e.label == "shared_returns:L51").unwrap().id();
        let anchor = bind(&m, "recap", &id).unwrap();
        assert!(bind(&m, "example_input", &id).is_none());
        m["shared_returns"]["55"]["expression"] = json!("OTHER");
        assert!(verify(&m, "recap", &anchor));
        m["shared_returns"]["51"]["expression"] = json!("OTHER");
        assert!(!verify(&m, "recap", &anchor));
    }

    #[test]
    fn shared_write_review_requires_the_same_target_value_and_revision() {
        let mut m = output_material();
        m["shared_writes"] = json!({"51":{"lesson":"failure","target":"*out","value":"NULL"}});
        m["article_contract"] = json!({"evidence":{"answer":["shared_writes"]}});
        let id = entries(&m).into_iter().find(|e| e.label == "shared_writes:L51").unwrap().id();
        let anchor = bind(&m, "answer", &id).unwrap();
        assert!(verify(&m, "answer", &anchor));
        assert!(bind(&m, "example_input", &id).is_none());
        for key in ["target", "value", "lesson"] {
            let mut changed = m.clone();
            changed["shared_writes"]["51"][key] = json!("other");
            assert!(!verify(&changed, "answer", &anchor));
        }
        m["revision"] = json!("next");
        assert!(!verify(&m, "answer", &anchor));
    }

    #[test]
    fn glossary_quote_is_located_before_evidence_binding() {
        let m = output_material();
        let target = "terms.准备（prepare_data）";
        let id = entries(&m).into_iter().find(|e| e.label == "calculation_steps[0]").unwrap().id();
        let mut vars = article_repair::tests::fixture();
        vars.insert("material".into(), m.to_string());
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["terms"]["准备（prepare_data）"] = json!("准备工作使用额外参数");
        vars.insert("article_draft".into(), draft.to_string());
        let snapshot = structured::scope::Snapshot::bind(&vars).unwrap();
        let mut raw = json!({"summary":"核对结果","findings":[{"kind":"FACT","target":"terms",
            "quote":"准备工作使用额外参数","evidence":id,"impact":"含义不清","suggestion":"核实参数"}]});
        let read = |s: &structured::scope::Snapshot, r: &Value| {
            let receipt = s.decode_initial(&r.to_string(), &m).unwrap();
            parse(&receipt).unwrap().remove(0).target
        };
        assert_eq!(read(&snapshot, &raw), target);
        draft["terms"]["另一个"] = json!("准备工作使用额外参数");
        vars.insert("article_draft".into(), draft.to_string());
        let duplicate = structured::scope::Snapshot::bind(&vars).unwrap();
        assert_eq!(read(&duplicate, &raw), "findings");
        raw["findings"][0]["kind"] = json!("GAP");
        raw["findings"][0]["quote"] = json!("");
        raw["findings"][0]["evidence"] = m["code"][0].clone();
        assert_eq!(read(&snapshot, &raw), "terms");
        let schema = snapshot.parameters(Some(&m));
        let branches = schema["properties"]["findings"]["items"]["anyOf"].as_array().unwrap();
        let parent = branches.iter().find(|v| v["properties"]["target"]["enum"] == json!(["terms"])).unwrap();
        assert_eq!(parent["properties"]["kind"]["enum"], json!(["GAP"]));
        assert_eq!(parent["properties"]["quote"]["enum"], json!([""]));
    }

    #[test]
    fn reviewer_sees_call_and_return_sites_in_the_callers_file() {
        let mut m = output_material();
        let path = "/calculation_steps/0/definition/decisions/0/assignment/null_exit";
        m.pointer_mut(path).unwrap()[0]["returned"] = json!(7);
        let id = entries(&m).into_iter().find(|e| e.label == "calculation_steps[0]").unwrap().id();
        let shown = article_repair::local_review_source(&m.to_string(), &["terms.load"]).unwrap();
        let view: Value = decode(shown.lines().last().unwrap()).unwrap();
        let chain = view.pointer(path).unwrap();
        assert_eq!(chain[0]["call_site"], json!({"callee":"read_data","call_line":5,"return_line":7}));
        assert!(chain[1].get("call_site").is_none());
        assert_eq!(view["review_evidence_ids"]["by_target"]["terms.load"][&id], "calculation_steps[0]");
        assert!(bind(&m, "terms.load", &id).is_some());
    }

    #[test]
    fn sentence_patch_does_not_prepend_a_second_output_qualification() {
        let mut vars = article_repair::tests::fixture();
        let raw = output_material();
        let m: Material = decode(&raw.to_string()).unwrap();
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        for (&line, note) in &mut draft.notes {
            if let Some(fixed) = review_calls::call_note(&m, line) {
                *note = fixed;
            }
        }
        draft.explanation = "先检查输入。ready 的成败说明需要修订。最后核对结果。".into();
        let mut replacement = "ready 为 false 时需要核对失败路径。".to_owned();
        calculation_steps::context::qualify_output(&m, "explanation", &mut replacement);
        let sentence = "ready 为 false 时需要核对失败路径。";
        assert_ne!(replacement, sentence);
        draft.explanation =
            replacement.strip_suffix(sentence).unwrap().to_owned() + &draft.explanation;
        vars.insert("material".into(), raw.to_string());
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        let mut repair = article_repair::Repair::prepare(&vars, r#"TARGETS: ["explanation"]"#)
            .unwrap()
            .unwrap();
        repair
            .anchor_polish(
                &draft,
                "explanation",
                "explanation：修订「成败说明需要修订」。",
            )
            .unwrap();
        let patch = json!({"base":repair.binding().base,"changes":[{"target":"explanation","value":sentence}]});
        let next: Draft = decode(&repair.apply(&patch.to_string()).unwrap()).unwrap();
        assert_eq!(
            next.explanation,
            draft
                .explanation
                .replace("ready 的成败说明需要修订。", sentence)
        );
    }

    #[test]
    fn guarded_return_does_not_prove_a_previous_operation_failed() {
        let mut raw = output_material();
        raw["code"][0] = json!("value = load(prepare, &ready);");
        raw["calculation_steps"][0]["definition"]["decisions"][0]["assignment"]["position"] =
            json!(2);
        let m: Material = decode(&raw.to_string()).unwrap();
        let correct = "第 43 行判断 ready == false：条件成立，于是第 43 行返回 NULL。";
        for subject in ["prepare_data", "prepare"] {
            let bad = correct.replace("条件成立", &format!("条件成立说明 {subject} 失败"));
            assert!(article_contract::prose_error(&m, &bad)
                .unwrap()
                .contains("先前操作"));
            let mut text = format!("先核对输入。{bad}继续。{bad}");
            assert!(identifier_facts::restore_citations(&m, &mut text));
            assert_eq!(text, format!("先核对输入。{correct}继续。{correct}"));
            assert!(!identifier_facts::restore_citations(&m, &mut text));
        }
        let bad = correct.replace("条件成立", "条件成立说明 prepare 失败");
        for mut safe in [
            bad.replace("prepare", "other"),
            bad.replace("说明", "不能说明"),
            bad.replace("说明", "说明可能是"),
            bad.replace("第 43 行返回", "第 44 行返回"),
            bad.replace("== false", "!= false"),
            format!("“{bad}”"),
            bad.replace("。", "吗？"),
        ] {
            assert!(
                !identifier_facts::restore_citations(&m, &mut safe),
                "{safe}"
            );
        }
        let no_input: Material = decode(&output_material().to_string()).unwrap();
        assert!(!identifier_facts::restore_citations(
            &no_input,
            &mut bad.clone()
        ));
        raw["calculation_steps"][0]["definition"]["decisions"][0]["assignment"]["null_exit"][0]
            ["prior_call"] = Value::Null;
        let legacy: Material = decode(&raw.to_string()).unwrap();
        assert!(!identifier_facts::restore_citations(
            &legacy,
            &mut bad.clone()
        ));
    }

    #[test]
    fn prose_checks_explicit_return_actions_against_the_current_predicate() {
        let mut raw = output_material();
        for (rhs, value) in [(false, "true"), (true, "false")] {
            raw["calculation_steps"][0]["definition"]["decisions"][0]["equals"] = json!(rhs);
            raw["code"][1] = json!(format!("if (ready == {rhs}) return NULL;"));
            let m: Material = decode(&raw.to_string()).unwrap();
            let bad = format!("ready 为 {value} 时，执行第 43 行。");
            assert!(article_contract::prose_error(&m, &bad)
                .unwrap()
                .contains("返回路径"));
            for safe in [
                bad.replace("执行", "跳过"),
                bad.replace("ready", "other_ready"),
                bad.replace("第 43 行", "第 45 行"),
                bad.replace("。", "吗？"),
                format!("“{bad}”不成立。"),
            ] {
                assert!(article_contract::prose_error(&m, &safe).is_none(), "{safe}");
            }
        }
    }

    #[test]
    fn completion_does_not_determine_the_output_or_business_outcome() {
        let mut raw = output_material();
        raw["question"] = json!("load 返回后，如何用 ready 判断加载是否成功？");
        raw["coverage"]["observe"] = json!("记录加载后的 ready，失败时检查是否返回 NULL。");
        let m: Material = decode(&raw.to_string()).unwrap();
        for bad in [
            "load 正常返回就说明加载成功。",
            "load() 调用完成就表示 ready 一定为 false。",
            "load 返回就意味着 ready 为 true。",
        ] {
            let error = article_contract::prose_error(&m, bad).unwrap();
            assert!(error.contains("第 8 行写入 true") && error.contains("第 12 行写入 false"));
            let review = format!("VERDICT: REJECT\nTARGETS: [\"recap\"]\nrecap: [FACT]「原文」「依据」建议改为{bad}");
            assert!(evidence::repair_conflict(&m, &Value::Null, &review).is_some());
        }
        for safe in [
            "load 正常返回就说明加载成功吗？",
            "“load 返回就意味着 ready 为 true”不成立。",
            "若 load 返回且 ready 为 true，则继续。",
            "unload 返回就说明加载成功。",
            "load 返回后检查 ready 是否为 true。",
        ] {
            assert!(article_contract::prose_error(&m, safe).is_none(), "{safe}");
        }
        let mut body = "ready 为 false 表示加载失败。".to_owned();
        calculation_steps::context::qualify_output(&m, "explanation", &mut body);
        assert!(body.contains("正常返回") && body.contains("第 43 行"));
        let once = body.clone();
        calculation_steps::context::qualify_output(&m, "explanation", &mut body);
        assert_eq!(body, once);
        let mut recap = "read_data 写回 ready，仅凭它无法确认 prepare_data 是否成功。".to_owned();
        let authored = recap.clone();
        recap.push_str("这里的成功或失败以 prepare_data 之后那次 read_data 的结果为准。仅凭 ready 不能判定 prepare_data 失败。");
        calculation_steps::context::qualify_output(&m, "recap", &mut recap);
        assert_eq!(recap, authored);
        raw["calculation_steps"][0]["definition"]["decisions"][0]["assignment"]["null_exit"][1]
            ["other_exits"] = json!([]);
        let legacy: Material = decode(&raw.to_string()).unwrap();
        assert!(article_contract::prose_error(&legacy, "load 返回就说明加载成功。").is_none());
        let mut text = "ready 为 false 表示加载失败。".to_owned();
        calculation_steps::context::qualify_output(&legacy, "explanation", &mut text);
        assert_eq!(text, "ready 为 false 表示加载失败。");
    }

    #[test]
    fn qualified_operation_terms_require_corresponding_output_evidence() {
        let mut raw = output_material();
        raw["question"] = json!("load_cached 返回后，如何用 cached_ready 判断加载是否成功？");
        raw["coverage"]["observe"] = json!("记录加载后的 cached_ready，失败时检查是否返回 NULL。");
        raw["code"] = json!([
            "value = load_cached(&cached_ready);",
            "if (cached_ready == false) return NULL;"
        ]);
        let d = &mut raw["calculation_steps"][0]["definition"]["decisions"][0];
        d["flag"] = json!("cached_ready");
        d["callee"] = json!("load_cached");
        let chain = &mut d["assignment"]["null_exit"];
        chain[0]["symbol"] = json!("load_cached");
        chain[1]["other_exits"] = json!([
            {"line":8,"value":true,"returned":9,"result":"item"},
            {"line":10,"value":false,"returned":10,"result":"NULL"},
            {"line":11,"value":true,"returned":11,"result":"other"}
        ]);
        let m: Material = decode(&raw.to_string()).unwrap();
        let generated = article_batches::GeneratedTerms::derive_for(&m).unwrap();
        let flag = generated.definition("cached_ready").unwrap();
        for part in [
            "第 8 行写入 true 后返回 item",
            "第 11 行写入 true 后返回 other",
            "第 10、12 行写入 false 后返回 NULL",
        ] {
            assert!(flag.contains(part), "{flag}");
        }
        let label = "加载（cached 路径）";
        let meaning = generated.definition(label).unwrap();
        assert!(meaning.contains("read_data") && meaning.contains("反映后一次调用的结果"));
        assert_eq!(generated.definition("加载（load_cached）"), Some(meaning));
        assert_eq!(generated.fact_id(label, meaning), Some("calculation_steps[0].operation"));
        assert_eq!(generated.fact_id("加载（load_cached）", meaning), generated.fact_id(label, meaning));
        assert_eq!(generated.fact_id(label, "未核实"), None);
        assert!(generated_calculation(&raw, &format!("terms.{label}")).is_some());
        for other in [
            "加载",
            "加载（cache 路径）",
            "读取（cached 路径）",
            "加载（other）",
        ] {
            assert!(generated.definition(other).is_none());
        }
        raw["question"] = json!("load_cached 返回后，如何用 ready 判断加载是否成功？");
        raw["coverage"]["observe"] = json!("记录加载后的 ready，失败时检查是否返回 NULL。");
        raw["calculation_steps"][0]["definition"]["decisions"][0]["flag"] = json!("ready");
        assert!(generated_calculation(&raw, &format!("terms.{label}")).is_none());
    }

    #[test]
    fn reviewer_sees_verified_facts_even_when_the_writer_uses_a_new_label() {
        let raw = output_material();
        let m: Material = decode(&raw.to_string()).unwrap();
        let mut terms = BTreeMap::from([("加载（fetch）".to_owned(), "从缓存读取".to_owned())]);
        let mut replay = terms.clone();
        article_batches::GeneratedTerms::bind(&m, &mut replay);
        assert_eq!(terms, replay);
        identifier_facts::bind_glossary(&m, &mut terms);
        assert_eq!(terms["加载（fetch）"], "从缓存读取");
        assert!(terms["ready"].contains("read_data"));
        let mut vars = article_repair::tests::fixture();
        vars.insert("material".into(), raw.to_string());
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["terms"] = json!(terms);
        let view = |draft: &Value| {
            let mut vars = vars.clone();
            vars.insert("article_draft".into(), draft.to_string());
            article_repair::separate_source_notes(&vars, &draft.to_string())
                .map(|s| decode::<Value>(&s).unwrap())
        };
        let review = view(&draft).unwrap();
        assert_eq!(review["read_only_source_terms"], json!({
            "load": {"fact":"calculation_steps[0].call_order","meaning":terms["load"]},
            "ready": {"fact":"calculation_steps[0].output_flag","meaning":terms["ready"]}
        }));
        assert_eq!(review["terms"], json!({"加载（fetch）":"从缓存读取"}));
        let editable = review["editable_targets"].as_array().unwrap();
        assert!(editable.contains(&json!("terms.加载（fetch）")));
        assert!(!editable.contains(&json!("terms.ready")));
        draft["terms"]["ready"] = json!("手写定义");
        let changed = view(&draft).unwrap();
        assert!(changed["read_only_source_terms"].get("ready").is_none());
        assert!(changed["editable_targets"].as_array().unwrap().contains(&json!("terms.ready")));
        draft["read_only_source_terms"] = review["read_only_source_terms"].clone();
        assert!(view(&draft).is_none());
    }

    #[test]
    fn review_catalog_and_approval_share_the_current_writable_inventory() {
        let m = output_material();
        let mut vars = article_repair::tests::fixture();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        let source = m.to_string();
        let material: Material = decode(&source).unwrap();
        let terms = article_batches::GeneratedTerms::derive_for(&material).unwrap();
        draft["terms"] = json!({"ready":terms.definition("ready").unwrap(),"准备（prepare_data）":"执行准备"});
        vars.insert("material".into(), source.clone());
        vars.insert("article_draft".into(), draft.to_string());
        let shown = article_repair::separate_source_notes(&vars, &draft.to_string()).unwrap();
        let prompt = article_repair::number_review_source(&source, &draft.to_string(), &source).unwrap();
        let payload: Value = decode(prompt.lines().last().unwrap()).unwrap();
        let options = &payload["review_evidence_ids"]["by_target"];
        let fields = article_repair::review_targets(&draft.to_string(), &source).unwrap();
        for key in options.as_object().unwrap().keys() {
            assert!(fields.as_array().unwrap().contains(&json!(key)));
        }
        let target = "terms.准备（prepare_data）";
        assert_eq!(options[target], scoped_options(&m, target));
        assert!(options[target].as_object().unwrap().values().any(|label| label == "calculation_steps[0]"));
        assert!(options.get("terms.ready").is_none());
        assert!(options.get("terms.read_data").is_none());
        let full = format!("{prompt}\n{shown}");
        let bind = |p: &str| publication::bind_article_review("VERDICT: PASS", p, &vars, None);
        let receipt = bind(&full).unwrap();
        assert!(publication::require_review(&receipt, &source, &draft.to_string()).is_ok());
        assert!(bind(&full.replace("calculation_steps[0].output_flag", "changed")).is_err());
        assert!(bind(&full.replace(&format!("\"{target}\""), "\"terms.ready\"")).is_err());
        let mut changed = draft.clone();
        changed["terms"]["ready"] = json!("手写定义");
        let updated = article_repair::number_review_source(&source, &changed.to_string(), &source).unwrap();
        let updated: Value = decode(updated.lines().last().unwrap()).unwrap();
        assert!(updated["review_evidence_ids"]["by_target"]["terms.ready"].is_object());
    }

    #[test]
    fn failure_label_requires_both_observation_and_verified_false_exit() {
        let mut m = output_material();
        m["question"] = json!("load 返回后，如何用 ready 判断加载是否成功？");
        m["coverage"]["observe"] = json!("记录加载后的 ready，失败时检查是否返回 NULL。");
        let material: Material = decode(&m.to_string()).unwrap();
        let mut terms = BTreeMap::from([
            ("加载失败".to_owned(), "猜测前一步失败".to_owned()),
            ("连接失败".to_owned(), "保留其他定义".to_owned()),
        ]);
        article_batches::GeneratedTerms::bind(&material, &mut terms);
        let meaning = &terms["加载失败"];
        assert!(meaning.contains("read_data 返回 NULL") && meaning.contains("ready 为 false"));
        assert!(meaning.contains("无法确定失败原因"));
        assert_eq!(terms["连接失败"], "保留其他定义");
        assert!(article_repair::generated_target("terms.加载失败", &material, &json!({"terms":terms})));
        assert!(generated_calculation(&m, "terms.加载失败").is_some());
        assert!(generated_calculation(&m, "terms.连接失败").is_none());
        let mut incomplete = m.clone();
        incomplete["coverage"]["observe"] = json!("观察 ready 和加载路径。");
        assert!(generated_calculation(&incomplete, "terms.加载失败").is_none());
        let mut opposite = m.clone();
        opposite["calculation_steps"][0]["definition"]["decisions"][0]["equals"] = json!(true);
        assert!(generated_calculation(&opposite, "terms.加载失败").is_none());
        m["calculation_steps"][0]["definition"]["decisions"][0]["assignment"]["null_exit"][1]
            ["other_exits"] = json!([]);
        assert!(generated_calculation(&m, "terms.加载失败").is_none());
    }

    #[test]
    fn calculation_citation_never_unlocks_an_engine_definition() {
        let m = output_material();
        let material: Material = decode(&m.to_string()).unwrap();
        let terms = article_batches::GeneratedTerms::derive_for(&material).unwrap();
        let mut vars = article_repair::tests::fixture();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["terms"]["ready"] = json!(terms.definition("ready").unwrap());
        vars.insert("material".into(), m.to_string());
        vars.insert("article_draft".into(), draft.to_string());
        let target = "terms.ready";
        let ids = scoped_options(&m, target);
        let id = ids.as_object().unwrap().keys().next().unwrap();
        let raw = json!({"summary":"核对结果","findings":[{"kind":"GAP","target":target,
            "quote":"","evidence":id,"impact":"含义不清","suggestion":"补充返回条件"}]})
        .to_string();
        let response = structured::decode_bound_review(&raw, &m).unwrap();
        assert!(!response.contains("findings.scope"));
        let snapshot = structured::scope::Snapshot::bind(&vars).unwrap();
        assert!(snapshot
            .check_initial(response.clone(), true)
            .unwrap_err()
            .contains("只读"));
        assert!(article_repair::check_rejection(
            &response,
            &vars["material"],
            &vars["article_draft"]
        )
        .is_err());
        let outside = entries(&m)
            .into_iter()
            .find(|e| e.label == "calculation_steps[1]")
            .unwrap()
            .id();
        let disputed = structured::decode_bound_review(&raw.replace(id, &outside), &m).unwrap();
        assert!(disputed.contains("findings.scope"));
        let mut ledger = structured::scope::Ledger::default();
        ledger.observe_bound(&disputed, &vars);
        let bound = ledger
            .material(Some(std::sync::Arc::new(m.clone())))
            .unwrap();
        assert_eq!(bound["_review_read_only_targets"], json!([target]));
        // A handwritten value at the same address remains editable.
        draft["terms"]["ready"] = json!("待修订");
        vars.insert("article_draft".into(), draft.to_string());
        ledger.observe_bound(&disputed, &vars);
        let bound = ledger.material(Some(std::sync::Arc::new(m))).unwrap();
        assert_eq!(bound["_review_read_only_targets"], json!([]));
        assert!(article_repair::check_rejection(
            &response,
            &vars["material"],
            &vars["article_draft"]
        )
        .is_ok());
    }

    #[test]
    fn generated_terms_and_ordered_recap_can_cite_only_their_own_calculation() {
        let m = output_material();
        let material: Material = decode(&m.to_string()).unwrap();
        let terms = article_batches::GeneratedTerms::derive_for(&material).unwrap();
        let list = entries(&m);
        let id = list
            .iter()
            .find(|e| e.label == "calculation_steps[0]")
            .unwrap()
            .id();
        let unrelated = list
            .iter()
            .find(|e| e.label == "calculation_steps[1]")
            .unwrap()
            .id();
        let full = review_view(&m, None);
        assert_eq!(full["by_target"]["recap"][&id], "calculation_steps[0]");
        let receipt = bind(&m, "recap", &id).unwrap();
        assert!(verify(&m, "recap", &receipt));
        assert!(bind(&m, "recap", &unrelated).is_none());
        let mut partial = m.clone();
        partial["calculation_steps"][0]["definition"]["decisions"][0]["assignment"]
            ["null_exit"][0]["prior_call"] = Value::Null;
        assert!(generated_calculation(&partial, "recap").is_none());
        for target in ["terms.准备（prepare_data）", "terms.Read (read_data)", "terms.read_data"] {
            let receipt = bind(&m, target, &id).unwrap();
            assert!(verify(&m, target, &receipt));
            assert!(bind(&partial, target, &id).is_none());
            assert!(bind(&m, target, &unrelated).is_none());
            assert_eq!(scoped_options(&m, target)[&id], "calculation_steps[0]");
        }
        for target in ["terms.准备（prepare）", "terms.准备（prepare_data）.extra", "terms.准备（other）", "terms.准备（ready）"] {
            assert!(bind(&m, target, &id).is_none());
        }
        let order = terms.definition("load").unwrap();
        assert!(order.contains("第 4 行先调用 prepare_data"));
        assert!(order.contains("第 5 行再调用 read_data"));
        for key in ["ready", "load"] {
            let target = format!("terms.{key}");
            assert!(terms.definition(key).is_some());
            assert_eq!(full["by_target"][&target][&id], "calculation_steps[0]");
            assert_eq!(
                scoped_options(&m, &target),
                review_view(&m, Some(&[&target]))["by_target"][&target]
            );
            let receipt = bind(&m, &target, &id).unwrap();
            assert!(verify(&m, &target, &receipt));
            assert!(bind(&m, &target, &unrelated).is_none());
            assert!(!verify(&m, "terms.other", &receipt));
            let mut changed = m.clone();
            changed["calculation_steps"][0]["definition"]["decisions"][0]["assignment"]
                ["null_exit"][0]["prior_call"]["line"] = json!(3);
            assert!(!verify(&changed, &target, &receipt));
            let claim = Finding {
                target: target.clone(),
                reason: "[GAP]「prepare_data」缺少调用顺序".into(),
            };
            assert!(evidence::supported(&claim, &m, &Value::Null));
        }
        for target in ["terms", "terms.other", "terms.load.extra", "notes.42"] {
            assert!(bind(&m, target, &id).is_none());
            let claim = Finding {
                target: target.into(),
                reason: "[GAP]「prepare_data」缺少调用顺序".into(),
            };
            assert!(!evidence::supported(&claim, &m, &Value::Null));
        }
        let mut stale = m.clone();
        stale["symbol"] = json!("changed");
        assert!(scoped_options(&stale, "terms.ready")
            .as_object()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn local_review_only_offers_handles_accepted_by_the_same_field_gate() {
        let m = json!({"revision":"pinned","source_path":"a.c","start_line":37,
            "code":["flush(x);", "return;"],
            "article_contract":{"evidence":{"introduction":["local_call_context"],
                "terms":["local_call_context"],"explanation":["local_call_context"]}},
            "local_call_context":[{"call_path":"a.c","call_line":37,"standalone":true,
                "via":"flush"}]});
        let full = view(&m);
        assert_eq!(full.as_object().unwrap().len(), 3);
        let raw = m.to_string();
        for targets in [
            &["notes.38"][..],
            &["notes.37"],
            &["terms.flush"],
            &["introduction", "recap"],
        ] {
            let prompt = article_repair::local_review_source(&raw, targets).unwrap();
            let rendered: Value = decode(prompt.split_once('\n').unwrap().1).unwrap();
            assert_eq!(rendered["code"][0]["source"], m["code"][0]);
            assert_eq!(rendered["local_call_context"], m["local_call_context"]);
            let ids = &rendered["review_evidence_ids"];
            for id in full.as_object().unwrap().keys() {
                for target in targets {
                    assert_eq!(
                        !ids["common"][id].is_null() || !ids["by_target"][target][id].is_null(),
                        bind(&m, target, id).is_some()
                    );
                }
                if !targets.iter().any(|key| bind(&m, key, id).is_some()) {
                    assert!(!prompt.contains(id));
                }
            }
        }
        let full_prompt = article_repair::number_prompt_source(&raw, &raw).unwrap();
        assert!(article_repair::presents_numbered_material(
            &raw,
            None,
            &full_prompt
        ));
        let payload: Value = decode(full_prompt.split_once('\n').unwrap().1).unwrap();
        let ids = &payload["review_evidence_ids"];
        assert_eq!(ids["common"].as_object().unwrap().len(), 2);
        let fields = ids["by_target"].as_object().unwrap();
        assert_eq!(fields.len(), 4);
        for key in ["notes.37", "terms", "introduction", "explanation"] {
            assert_eq!(fields[key], scoped_options(&m, key));
            assert_eq!(fields[key].as_object().unwrap().len(), 1);
        }
        assert!(!fields.contains_key("notes.38"));
        assert_eq!(fields["terms"], scoped_options(&m, "terms.flush"));
    }

    #[test]
    fn empty_local_catalog_does_not_inherit_stale_handles() {
        let raw =
            json!({"start_line":1,"code":["x"],"review_evidence_ids":{"@old":"x"}}).to_string();
        let prompt = article_repair::local_review_source(&raw, &["notes.1"]).unwrap();
        assert!(!prompt.contains("review_evidence_ids"));
    }

    #[test]
    fn standalone_evidence_only_authorizes_the_corresponding_note() {
        let m = json!({"revision":"pinned","source_path":"a.c",
            "local_call_context":[{"call_path":"a.c","call_line":37,"standalone":true,
                "via":"flush","definition":{"code":["void flush(void) {}"]}}]});
        let ids = view(&m);
        let id = ids.as_object().unwrap().keys().next().unwrap();
        let anchor = bind(&m, "notes.37", id).unwrap();
        assert!(verify(&m, "notes.37", &anchor));
        assert!(bind(&m, "notes.38", id).is_none());
        assert!(bind(&m, "example_result", id).is_none());
    }

    #[test]
    fn resolved_condition_call_binds_only_its_visible_row() {
        let mut m = json!({"revision":"pinned","source_path":"a.c","start_line":7,
            "code":["if (unlikely(ready (bin))) {", "  return;"],
            "local_call_context":[{"call_path":"a.c","call_line":7,"via":"ready",
                "definition":{"source":{"path":"a.c","symbol":"ready"}}}]});
        let id = entries(&m)
            .into_iter()
            .find(|e| e.root == "local_call_context")
            .unwrap()
            .id();
        let anchor = bind(&m, "notes.7", &id).unwrap();
        assert!(verify(&m, "notes.7", &anchor));
        assert!(bind(&m, "notes.8", &id).is_none());
        assert!(bind(&m, "recap", &id).is_none());
        m["code"][0] = json!("if (already(bin)) {");
        assert!(!verify(&m, "notes.7", &anchor));
        m["code"][0] = json!("if (ready(bin)) {");
        m["source_path"] = json!("other.c");
        assert!(call_lines(&m, &m["local_call_context"][0]).is_none());
    }

    #[test]
    fn delegated_note_requires_the_exact_return_chain() {
        let mut m = json!({"revision":"pinned","source_path":"a.c","start_line":8,
            "code":["if (!fits(x,y)) {", " return 3;"],
            "local_call_context":[{"call_path":"a.c","call_line":8,"via":"fits",
                "definition":{"source":{"path":"a.c","symbol":"fits","start":4,"end":6},
                  "code":["int fits(int x,int y) {","return lower(y,x);","}"]}},
                {"call_path":"a.c","call_line":5,"via":"lower",
                "definition":{"source":{"path":"a.c","symbol":"lower","start":1,"end":3}}}]});
        let id = entries(&m).into_iter().find(|e| e.label == "local_call_context[1]").unwrap().id();
        let anchor = bind(&m, "notes.8", &id).unwrap();
        assert!(verify(&m, "notes.8", &anchor));
        assert!(bind(&m, "notes.9", &id).is_none());
        assert!(bind(&m, "notes.5", &id).is_none());
        for stmt in ["return lower(x,y);", "return other(y,x);", "lower(y,x); return 0;"] {
            m["local_call_context"][0]["definition"]["code"][1] = json!(stmt);
            assert!(!verify(&m, "notes.8", &anchor));
        }
        assert!(call_lines(&m, &m["local_call_context"][1]).is_none());
    }

    #[test]
    fn continuation_note_requires_the_same_pinned_invocation_on_replay() {
        let mut m = json!({"revision":"pinned","source_path":"a.c","symbol":"run",
            "start_line":37,"code":["flush(x,", "  true);","next();"],
            "calculation_steps":[{"function":"run","definition":{"paths":{
                "37":{"callee":"flush","returns":false,"end":38}}}}],
            "local_call_context":[{"call_path":"a.c","call_line":37,"standalone":true,"via":"flush"}]});
        let id = entries(&m)
            .into_iter()
            .find(|e| e.root == "local_call_context")
            .unwrap()
            .id();
        let full = review_view(&m, None);
        let fields = full["by_target"].as_object().unwrap();
        assert_eq!(fields.len(), 2);
        for key in ["notes.37", "notes.38"] {
            assert_eq!(fields[key][&id], "local_call_context[0]");
        }
        let anchor = bind(&m, "notes.38", &id).unwrap();
        assert!(verify(&m, "notes.38", &anchor));
        assert!(bind(&m, "notes.39", &id).is_none());
        for (field, value) in [
            ("callee", json!("other")),
            ("returns", json!(true)),
            ("end", json!(40)),
        ] {
            let mut changed = m.clone();
            changed["calculation_steps"][0]["definition"]["paths"]["37"][field] = value;
            assert!(!verify(&changed, "notes.38", &anchor));
        }
        m["calculation_steps"] = Value::Null;
        assert!(!verify(&m, "notes.38", &anchor));
        assert!(bind(&m, "notes.37", &id).is_some());
    }

    #[test]
    fn sample_selection_cannot_certify_a_measured_result() {
        let mut m = json!({"revision":"r","sample_selection":{"setup":"A","inclusion_rule":"B"},
            "article_contract":{"evidence":{"explanation":["sample_selection"],"example_result":["experiment.result"]}}});
        let id = entries(&m)
            .into_iter()
            .find(|e| e.root == "sample_selection")
            .unwrap()
            .id();
        let anchor = bind(&m, "explanation", &id).unwrap();
        assert!(bind(&m, "example_result", &id).is_none());
        m["sample_selection"]["inclusion_rule"] = json!("C");
        assert!(!verify(&m, "explanation", &anchor));
    }

    #[test]
    fn references_bind_every_member_and_replay_only_in_scope() {
        let mut m = json!({"revision":"rev1","start_line":7,"code":["use(x);"],
            "article_contract":{"evidence":{"terms":["calculation_origins"]}},
            "calculation_origins":{"member_writes":[{"code":"x--;","guards":[{"line":8}]}],
                "decrement_bounds":[{"min_after_decrement":1}]}});
        let ids = view(&m);
        let keys: Vec<_> = ids.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys.len(), 3);
        let joined = keys.join(",");
        let anchor = bind(&m, "terms.x", &joined).unwrap();
        assert!(verify(&m, "terms.x", &anchor));
        assert!(!verify(&m, "terms.y", &anchor));
        assert!(bind(&m, "recap", &joined).is_none());
        for other in [
            format!("{joined},@invalid"),
            format!("{joined},{}", keys[0]),
            anchor.clone(),
        ] {
            assert!(bind(&m, "terms.x", &other).is_none());
        }
        m["revision"] = json!("rev2");
        assert!(!verify(&m, "terms.x", &anchor));
        m["revision"] = json!("rev1");
        m["calculation_origins"]["member_writes"][0]["guards"][0]["line"] = json!(9);
        assert!(!verify(&m, "terms.x", &anchor));
    }

    #[test]
    fn prediction_can_pair_a_branch_with_its_observation_but_not_replace_measurements() {
        let mut m = json!({"revision":"r","coverage":{"observe":"观察失败路径"},
            "calculation_steps":[{"function":"load","steps":[{"line":18}]}],
            "supporting_evidence":[{"code":["return x;"]}],
            "article_contract":{"evidence":{"example_result":["coverage.observe","calculation_steps"]}}});
        let ids = view(&m);
        let joined = ids
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(ids.as_object().unwrap().len(), 3);
        let anchor = bind(&m, "example_result", &joined).unwrap();
        assert!(verify(&m, "example_result", &anchor));
        m["article_contract"]["evidence"]["example_result"] = json!(["experiment.result"]);
        assert!(!verify(&m, "example_result", &anchor));
    }

    #[test]
    fn typed_review_resolves_prompt_handles_and_rechecks_original_quote() {
        let mut vars = article_repair::tests::fixture();
        let mut m: Value = decode(&vars["material"]).unwrap();
        m["revision"] = json!("rev1");
        let raw = m.to_string();
        vars.insert("material".into(), raw.clone());
        let prompt = article_repair::number_prompt_source(&raw, &raw).unwrap();
        let ids = view(&m);
        let keys: Vec<_> = ids.as_object().unwrap().keys().take(2).cloned().collect();
        assert_eq!(keys.len(), 2);
        assert!(keys.iter().all(|id| prompt.contains(id)));
        let review = |quote: &str, ids: &str| {
            structured::decode_review(
                &json!({"summary":"核验",
            "findings":[{"kind":"FACT","target":"explanation","quote":quote,"evidence":ids,
                "impact":"读者无法判断生命周期","suggestion":"补充释放条件"}]})
                .to_string(),
                Some(&m),
            )
        };
        let error = review("根据当前分支", &format!("{},@unknown", keys[0])).unwrap_err();
        assert!(error.contains("第 2 个引用") && !error.contains("@unknown"));
        let response = review("根据当前分支", &keys.join(",")).unwrap();
        let mut gate = evidence::EvidenceReview::for_template(evidence::FORMAT, false);
        assert_eq!(gate.assess(&vars, &response).unwrap(), Some(response));
        assert!(gate
            .assess(&vars, &review("不存在的原文", &keys.join(",")).unwrap())
            .is_err());
        assert!(review("根据当前分支", "@unknown").is_err());
    }
}
