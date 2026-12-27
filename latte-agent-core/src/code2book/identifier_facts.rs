//! Conservative spelling checks against the article's source. Similarity
//! can request a correction, but never substitutes for an exact reference.
use super::*;
mod calls;
mod edges;
pub(super) use edges::framing as framing_calls;
mod result_flow;
pub(super) fn restore_citations(m: &Material, text: &mut String) -> bool {
    let returns = article_contract::return_sites::correct(m, text);
    let restored = calls::restore_headers(m, text);
    calculation_steps::context::trim_unproven_cause(m, text) || restored || returns
}

pub(super) use calls::{
    check_polish_advice, has_input, line_conflict, note_call_conflict, position_conflict,
    verified_counts,
};

pub(super) fn correct_source_citations(m: &Material, text: &mut String) -> bool {
    let restored = restore_citations(m, text);
    calls::correct_call_number(m, text) || restored
}

#[derive(Debug, Default)]
pub(super) struct Index {
    exit: Option<result_flow::Exit>,
    flow: Option<result_flow::Flow>,
    parameters: BTreeMap<String, String>,
    names: BTreeMap<String, usize>,
    calls: calls::ByLine,
    known: BTreeSet<String>,
}

// Keep Greek and Cyrillic letters inside a token. Splitting on every non-ASCII
// character can hide a spelling error or flag a fragment of a real name.
fn tokens(text: &str) -> impl Iterator<Item = &str> {
    spans(text).map(|m| m.as_str())
}

fn spans(text: &str) -> impl Iterator<Item = regex::Match<'_>> {
    static TOKEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[a-zA-Z0-9_\p{Greek}\p{Cyrillic}]+").unwrap()
    });
    TOKEN.find_iter(text)
}

// Only diagnose a single foreign letter between stable ASCII fragments.
// A missing qualifier is possible, but neither a wildcard nor a unique
// suggestion grants permission to replace a name in the draft.
fn mixed_candidate(token: &str, name: &str) -> bool {
    let Some((at, letter)) = token.char_indices().find(|(_, c)| !c.is_ascii()) else {
        return false;
    };
    let left = &token[..at];
    let right = &token[at + letter.len_utf8()..];
    if !right.is_ascii() || left.len() + right.len() < 5 {
        return false;
    }
    let Some(gap) = name.strip_prefix(left).and_then(|s| s.strip_suffix(right)) else {
        return false;
    };
    gap.len() == 1
        || (!left.is_empty()
            && !right.is_empty()
            && left.len().max(right.len()) >= 5
            && gap.contains('_'))
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    tokens(text).filter(|s| identifier(s) || !s.is_ascii())
}

// Keep this cache local to one validation pass. Repair and replay may
// supply different evidence even when the main source text is unchanged.
pub(super) struct References<'a> {
    material: &'a Material,
    names: std::cell::OnceCell<HashSet<String>>,
}

impl<'a> References<'a> {
    pub(super) fn new(material: &'a Material) -> Self {
        Self { material, names: Default::default() }
    }

    fn collect(&self) -> HashSet<String> {
        // Only values can supply a name. Schema keys and draft fields
        // (including the draft's glossary) never authorize an identifier.
        fn visit(names: &mut HashSet<String>, value: &Value) {
            match value {
                Value::String(s) => names.extend(words(s).filter(|s| s.is_ascii()).map(str::to_owned)),
                Value::Array(values) => values.iter().for_each(|v| visit(names, v)),
                Value::Object(map) => map.values().for_each(|v| visit(names, v)),
                _ => {}
            }
        }
        let m = self.material;
        let mut names = HashSet::new();
        visit(&mut names, &json!(m));
        // Article keys can contain English words unrelated to any symbol.
        for row in m.prerequisite_calls.as_deref().and_then(Value::as_array).into_iter().flatten() {
            visit(&mut names, &row["source"]["symbol"]);
            visit(&mut names, &row["code"]);
            visit(&mut names, &row["caller_signature"]);
        }
        visit(&mut names, &json!([
            m.callers, m.upstream_sources, m.argument_paths, m.branch_prediction,
            m.calculation_origins, m.macro_candidates, m.field_evidence, m.local_call_context
        ]));
        names
    }

    pub(super) fn conflict(&self, text: &str) -> Option<String> {
        self.edge_conflict(text).or_else(|| self.missing(text, false))
    }

    // Review suggestions may discuss absent identifiers. Intervene before
    // rewriting only for concrete calls. Check the whole merged draft later.
    pub(super) fn proposed_call(&self, text: &str) -> Option<String> {
        self.missing(text, true)
    }

    fn missing(&self, text: &str, calls_only: bool) -> Option<String> {
        // Ordinary prose and acronyms are ambiguous. Check compound names
        // and mixed-case calls, retaining exact case for evidence lookup.
        let missing = spans(text).find_map(|span| {
            let name = span.as_str();
            if name.len() < 6 || !identifier(name) {
                return None;
            }
            let compound = name.split('_').filter(|part| part.len() >= 2).nth(1).is_some();
            let call = text[span.end()..].trim_start().starts_with('(');
            if calls_only && !call {
                return None;
            }
            let camel_call = call && name.as_bytes().windows(2)
                    .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase());
            ((compound || camel_call) && !self.names.get_or_init(|| self.collect()).contains(name))
                .then_some(name)
        })?;
        Some(format!("标识符 {missing} 在本篇源码、实验材料和先修篇标题中均无依据，请核对名称。"))
    }

    pub(super) fn check(&self, field: &str, text: &str, failures: &mut article_repair::Failure) {
        if let Some(reason) = self.conflict(text) {
            failures.add(field, reason);
        }
    }
}

impl Index {
    fn build(m: &Material) -> Self {
        let mut index = Self::default();
        if graph_language(&m.source_path).ok() != Some("c") {
            return index;
        }
        let raw = m.code.join("\n");
        let Some(tree) = return_facts::parse_c(&raw) else {
            return index;
        };
        if let Some(function) = return_facts::definition(&tree, &raw, &m.symbol) {
            if let Some((exit, preceding)) = result_flow::Exit::derive(m, function, &raw) {
                index.flow = result_flow::Flow::derive(m, function, &raw, &exit, &preceding);
                index.exit = Some(exit);
            }
            index.parameters = simple_parameters(function, &raw).unwrap_or_default();
        }
        index
            .known
            .extend(tokens(&raw).filter(|s| !s.is_ascii()).map(str::to_owned));
        index.calls.supporting_headers(m);
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            index.calls.record_header(node, &raw, m.start_line);
            if node.kind() == "call_expression" {
                index.calls.record(node, &raw, m.start_line);
            }
            if matches!(
                node.kind(),
                "identifier" | "field_identifier" | "type_identifier"
            ) {
                let name = &raw[node.byte_range()];
                if identifier(name) {
                    let line = m.start_line.saturating_add(node.start_position().row);
                    index
                        .names
                        .entry(name.to_owned())
                        .and_modify(|n| *n = (*n).min(line))
                        .or_insert(line);
                }
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
        // Supporting snippets can disambiguate a real neighbor. They never
        // supply a fuzzy replacement for a name in the main excerpt.
        for snippet in &m.supporting_evidence {
            index.known.insert(snippet.source.symbol.clone());
            index.known.extend(
                snippet
                    .code
                    .iter()
                    .flat_map(|s| words(s))
                    .map(str::to_owned),
            );
        }
        for facts in [&m.calculation_origins, &m.field_evidence]
            .into_iter()
            .flatten()
        {
            index.include_code(facts);
        }
        if !m.macro_candidates.is_empty() {
            index.include_code(&json!(m.macro_candidates));
        }
        index
    }

    fn include_code(&mut self, value: &Value) {
        match value {
            Value::Object(obj) => {
                for (k, v) in obj {
                    if k == "code" {
                        for s in v
                            .as_str()
                            .into_iter()
                            .chain(v.as_array().into_iter().flatten().filter_map(Value::as_str))
                        {
                            self.known.extend(words(s).map(str::to_owned));
                        }
                    } else {
                        self.include_code(v);
                    }
                }
            }
            Value::Array(rows) => {
                for row in rows {
                    self.include_code(row);
                }
            }
            _ => {}
        }
    }

    fn plausible(&self, token: &str, name: &str) -> bool {
        if token.len().abs_diff(name.len()) > 1 || token == name {
            return false;
        }
        if token.contains('_') && name.contains('_') {
            // Leading qualifiers, type suffixes, and numbered variants can
            // distinguish unrelated APIs. Never guess across those boundaries.
            if token.len() < 8
                || name.len() < 8
                || token.as_bytes()[..2] != name.as_bytes()[..2]
                || token.split('_').count() != name.split('_').count()
                || token
                    .split('_')
                    .zip(name.split('_'))
                    .any(|(a, b)| a != b && a.len().min(b.len()) < 3)
                || token.bytes().any(|c| c.is_ascii_digit())
                || name.bytes().any(|c| c.is_ascii_digit())
                || token.strip_suffix('s') == Some(name)
                || name.strip_suffix('s') == Some(token)
            {
                return false;
            }
            return one_edit(token.as_bytes(), name.as_bytes());
        }
        // A bare English word is weak evidence. Only flag a stray suffix on
        // a spelling corroborated by a C type or a family of related names.
        if name.len() < 5 || !name.bytes().all(|c| c.is_ascii_alphabetic()) {
            return false;
        }
        let Some(extra) = token.strip_prefix(name) else {
            return false;
        };
        if extra.len() != 1 || !extra.as_bytes()[0].is_ascii_alphabetic() || extra == "s" {
            return false;
        }
        let prefix = format!("{name}_");
        self.names.contains_key(&format!("{name}_t"))
            || self
                .names
                .range(prefix.clone()..)
                .take_while(|(k, _)| k.starts_with(&prefix))
                .take(2)
                .count()
                == 2
    }
}

// One substitution, insertion, deletion or adjacent transposition. Inputs
// are short ASCII identifiers; no edit matrix or ranking is required.
fn one_edit(a: &[u8], b: &[u8]) -> bool {
    let common = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[common..], &b[common..]);
    match a.len().cmp(&b.len()) {
        std::cmp::Ordering::Less => a == &b[1..],
        std::cmp::Ordering::Greater => &a[1..] == b,
        std::cmp::Ordering::Equal => {
            !a.is_empty()
                && (a[1..] == b[1..]
                    || (a.len() >= 2 && a[0] == b[1] && a[1] == b[0] && a[2..] == b[2..]))
        }
    }
}

// A bare "type parameter" glossary key can be checked against a complete
// signature. Do not guess about pointer depth, qualifiers, or aliases.
fn simple_parameters(function: tree_sitter::Node<'_>, raw: &str) -> Option<BTreeMap<String, String>> {
    let mut decl = function.child_by_field_name("declarator")?;
    while decl.kind() == "pointer_declarator" {
        decl = decl.child_by_field_name("declarator")?;
    }
    let params = decl.child_by_field_name("parameters")?;
    let mut map = BTreeMap::new();
    let mut cursor = params.walk();
    for p in params.named_children(&mut cursor) {
        if p.kind() != "parameter_declaration" || p.named_child_count() != 2 {
            continue;
        }
        let ty = p.child_by_field_name("type")?;
        let name = p.child_by_field_name("declarator")?;
        if ty.kind() == "type_identifier" && name.kind() == "identifier"
            && map.insert(raw[name.byte_range()].to_owned(), raw[ty.byte_range()].to_owned()).is_some()
        {
            return None;
        }
    }
    Some(map)
}

fn parameter_key(m: &Material, key: &str) -> Option<String> {
    let (ty, name) = key.split_once(' ')?;
    if !identifier(ty) || !identifier(name) || ty.len() < 5 {
        return None;
    }
    let index = m.identifiers.get_or_init(|| Index::build(m));
    let actual = index.parameters.get(name)?;
    if index.names.contains_key(ty) || index.known.contains(ty) || !identifier(actual)
        || !one_edit(ty.as_bytes(), actual.as_bytes())
    {
        return None;
    }
    Some(format!("{actual} {name}"))
}

// For compound labels, repair only one extra interior letter. The stem must
// have its own entry, occur literally in the primary code, and be the prefix
// of a second pinned identifier explicitly quoted in this definition.
pub(super) fn family_label(
    m: &Material,
    terms: &BTreeMap<String, String>,
    key: &str,
    meaning: &str,
) -> Option<String> {
    let (stem, label) = key.split_once(' ')?;
    if !(6..=64).contains(&stem.len())
        || !stem.bytes().all(|c| c.is_ascii_lowercase())
        || !label.starts_with(|c: char| ('\u{4e00}'..='\u{9fff}').contains(&c))
        || terms.contains_key(stem)
    {
        return None;
    }
    let index = m.identifiers.get_or_init(|| Index::build(m));
    let belongs =
        |name: &str| name == stem || name.strip_prefix(stem).is_some_and(|s| s.starts_with('_'));
    if belongs(&m.symbol)
        || index.names.keys().chain(&index.known).any(|s| belongs(s))
        || m.local_call_context.iter().any(|entry| {
            entry["definition"]["source"]["symbol"]
                .as_str()
                .is_some_and(belongs)
        })
        || words(meaning).any(belongs)
    {
        return None;
    }
    let mut candidates = words(meaning)
        .filter(|token| index.names.contains_key(*token))
        .filter_map(|token| token.split_once('_').map(|(base, _)| base))
        .filter(|base| {
            stem.len() == base.len() + 1
                && base.is_ascii()
                && stem.starts_with(&base[..2])
                && stem.ends_with(&base[base.len() - 2..])
                && terms.contains_key(*base)
                && index.names.contains_key(*base)
                && one_edit(stem.as_bytes(), base.as_bytes())
        });
    let base = candidates.next()?;
    (!candidates.any(|other| other != base)).then(|| format!("{base} {label}"))
}

// Only normalize a newly generated glossary. Never overwrite another entry
// or silently rename a field in a scoped repair.
pub(super) fn bind_glossary(m: &Material, terms: &mut BTreeMap<String, String>) {
    let mut corrections = BTreeMap::new();
    for (key, meaning) in terms.iter() {
        if let Some(actual) = parameter_key(m, key)
            .or_else(|| calls::callee_key(m, key, meaning))
            .or_else(|| family_label(m, terms, key, meaning))
        {
            if !terms.contains_key(&actual) {
                corrections.entry(actual).and_modify(|old| *old = None).or_insert(Some(key.clone()));
            }
        }
    }
    for (actual, old) in corrections {
        if let Some(meaning) = old.and_then(|key| terms.remove(&key)) {
            terms.insert(actual, meaning);
        }
    }
    article_batches::GeneratedTerms::supply_outputs(m, terms);
}

// A dotted glossary key is a single literal name. Use only a unique
// spelling from the verification plan, never infer a namespace from C fields.
pub(super) fn glossary_key(m: &Material, key: &str) -> Option<String> {
    if let Some(actual) = parameter_key(m, key) {
        return Some(format!("术语键 {key} 与函数 {} 的形参声明 {actual} 不一致，请改名或删除重复项。", m.symbol));
    }
    let (prefix, rest) = key.split_once('.')?;
    if prefix.len() < 4 || rest.len() < 4 || !key.split('.').all(identifier) {
        return None;
    }
    let coverage = m.coverage.as_ref()?;
    let mut names = BTreeSet::new();
    for text in [&coverage.condition, &coverage.observe] {
        for token in text.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '.')) {
            let name = token.trim_end_matches('.');
            if key == name {
                return None;
            }
            if name.split_once('.').is_some_and(|(p, tail)| {
                tail == rest && identifier(p) && prefix.len() == p.len() + 1
                    && one_edit(prefix.as_bytes(), p.as_bytes())
            }) {
                names.insert(name);
            }
        }
    }
    if names.len() != 1 || m.code.iter().any(|line| line.contains(key)) {
        return None;
    }
    Some(format!("术语键 {key} 与验证计划中的 {} 拼写不同，请核对名称。", names.first()?))
}

pub(super) fn result_conflict(m: &Material, text: &str) -> Option<String> {
    if let Some(reason) = calculation_steps::callers::conflict(m, text) {
        return Some(reason);
    }
    let index = m.identifiers.get_or_init(|| Index::build(m));
    index.exit.as_ref()
        .and_then(|exit| exit.conflict(m, text))
        .or_else(|| index.flow.as_ref()?.conflict(m, text))
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    if let Some(reason) = result_conflict(m, text) {
        return Some(reason);
    }
    let index = m.identifiers.get_or_init(|| Index::build(m));
    if index.names.is_empty() {
        return None;
    }
    let callers: BTreeMap<_, _> = m.calculation_steps.iter().filter_map(|g| g.caller()).collect();
    for token in words(text).filter(|s| s.len() >= 6) {
        if callers.contains_key(token) {
            continue;
        }
        if index.names.contains_key(token) || index.known.contains(token) || token == m.symbol {
            continue;
        }
        // The byte-oriented edit distance below only accepts ASCII.
        if !token.is_ascii() {
            let mut matches = index
                .names
                .iter()
                .filter(|(name, _)| mixed_candidate(token, name));
            if let Some((name, line)) = matches.next() {
                if matches.next().is_none()
                    && !callers.keys().any(|other| mixed_candidate(token, other))
                    && !index
                        .known
                        .iter()
                        .any(|other| other != name && mixed_candidate(token, other))
                {
                    return Some(format!(
                        "标识符 {token} 混用了不同字母，{} 第 {line} 行出现 {name}。请核对拼写。",
                        m.source_path
                    ));
                }
            }
            continue;
        }
        let mut candidates = index
            .names
            .iter()
            .filter(|(name, _)| {
                // A doubled first letter changes the two-byte prefix. Allow
                // this exception only for the pinned entry symbol, never
                // arbitrary neighboring APIs or an extra qualifier.
                let doubled = name.as_str() == m.symbol
                    && name.len() >= 8
                    && name.contains('_')
                    && name.as_bytes()[0].is_ascii_alphabetic()
                    && token.as_bytes()[0] == name.as_bytes()[0]
                    && &token[1..] == name.as_str();
                doubled || index.plausible(token, name)
            });
        let mut alternatives = callers.iter().filter(|(name, _)| index.plausible(token, name));
        let caller = alternatives.next();
        let Some((name, line)) = candidates.next() else {
            if let Some((name, path)) = caller.filter(|_| alternatives.next().is_none()) {
                return Some(format!("调用点所在函数为 {name}（{path}），请核对 {token} 的拼写。"));
            }
            continue;
        };
        if candidates.next().is_some() || caller.is_some() {
            continue;
        }
        return Some(format!(
            "固定材料中找不到标识符 {token}，{} 第 {line} 行出现 {name}。请核对拼写或改用文字描述。",
            m.source_path
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.code = vec![
            "void alloc(buffer_t *buffer) {".into(),
            "    flush_buffer(buffer); }".into(),
        ];
        m
    }

    #[test]
    fn compound_label_needs_an_independent_source_and_glossary_match() {
        let mut m = fixture();
        m.code = vec!["void alloc(void) { buffer_load(buffer); }".into()];
        let key = "buftfer 加载（load）";
        let target = "buffer 加载（load）";
        let meaning = "调用 buffer_load 加载内容。";
        let mut terms = BTreeMap::from([
            ("buffer".to_string(), "保存内容的缓冲区。".to_string()),
            (key.to_string(), meaning.to_string()),
        ]);
        assert_eq!(
            family_label(&m, &terms, key, meaning).as_deref(),
            Some(target)
        );
        for other in [
            "使用 buffer 完成加载。",
            "参考 buffer_other。",
            "buftfer 是 buffer_load 的别名。",
        ] {
            assert!(family_label(&m, &terms, key, other).is_none());
        }
        let mut collision = terms.clone();
        collision.insert(target.to_owned(), "已有定义。".into());
        let before = collision.clone();
        bind_glossary(&m, &mut collision);
        assert_eq!(collision, before);
        let mut issues = article_repair::Failure::default();
        article_contract::check_body_prose(&m, &collision, "", "", "", &mut issues);
        assert!(issues.only_field(&format!("terms.{key}")));
        bind_glossary(&m, &mut terms);
        assert_eq!(terms[target], meaning);
        assert!(!terms.contains_key(key));
        let once = terms.clone();
        bind_glossary(&m, &mut terms);
        assert_eq!(terms, once);
        terms.remove("buffer");
        assert!(family_label(&m, &terms, key, meaning).is_none());
        let mut ambiguous = fixture();
        ambiguous.code = vec!["void alloc(void) { buffer_load(buffer); butfer_load(butfer); }".into()];
        let mut aliases = before.clone();
        aliases.insert("butfer".into(), "另一种结构。".into());
        assert!(family_label(&ambiguous, &aliases, key, "对照 buffer_load 和 butfer_load。").is_none());
        let mut neighbor = fixture();
        neighbor.code = vec!["void alloc(void) { buffer_load(buffer); buftfer_free(); }".into()];
        assert!(family_label(&neighbor, &before, key, meaning).is_none());
    }

    #[test]
    fn glossary_binds_only_unambiguous_simple_parameter_declarations() {
        let mut m = fixture();
        m.code = vec!["void *alloc(index_t slot, index_t *other, size_t count) { return 0; }".into()];
        let mut terms = BTreeMap::from([("imdex_t slot".to_owned(), "编号".to_owned())]);
        assert!(glossary_key(&m, "imdex_t slot").unwrap().contains("index_t slot"));
        bind_glossary(&m, &mut terms);
        assert_eq!(terms["index_t slot"], "编号");
        for key in ["index_t slot", "imdex_t other", "imdex_t / slot", "imdex_t unknown", "size_t slot"] {
            assert!(glossary_key(&m, key).is_none(), "{key}");
        }
        terms.insert("imdex_t slot".into(), "另一条".into());
        let before = terms.clone();
        bind_glossary(&m, &mut terms);
        assert_eq!(terms, before);
        terms.remove("index_t slot");
        terms.insert("indexx_t slot".into(), "第三条".into());
        let before = terms.clone();
        bind_glossary(&m, &mut terms);
        assert_eq!(terms, before);
    }

    #[test]
    fn caller_and_plan_key_have_separate_spelling_sources() {
        let mut m = fixture();
        m.calculation_steps = serde_json::from_value(json!([{
            "function":"cache_fetch_small","caller_path":"api.h","steps":[]
        }])).unwrap();
        assert!(conflict(&m, "cahce_fetch_small").unwrap().contains("api.h"));
        assert!(conflict(&m, "cache_fetch_small").is_none());
        m.coverage = Some(serde_json::from_value(json!({
            "condition":"确认 opt.cache 开启", "observe":"检查返回值", "stages":["state"]
        })).unwrap());
        assert!(glossary_key(&m, "topt.cache").unwrap().contains("opt.cache"));
        assert!(glossary_key(&m, "opt.cache").is_none());
        assert!(glossary_key(&m, "topt.other").is_none());
        m.coverage.as_mut().unwrap().observe = "读取 topt.cache".into();
        assert!(glossary_key(&m, "topt.cache").is_none());
    }

    #[test]
    fn only_a_unique_source_name_can_challenge_a_spelling() {
        let m = fixture();
        for typo in [
            "bufferl",
            "flush_bufffer",
            "fluhs_buffer",
            "flush_bufer",
            "flush_buXfer",
        ] {
            let error = conflict(&m, typo).unwrap();
            assert!(error.contains(typo) && error.contains("a.c 第 4"));
        }
        for ok in [
            "buffer",
            "buffers",
            "buffer2",
            "flush_buffers",
            "buffer_t",
            "flush_buffer",
            "A、B 是示例变量",
            "a longer example",
            "flush_buffer_fast",
        ] {
            assert!(conflict(&m, ok).is_none(), "{ok}");
        }
        let mut m = fixture();
        m.code.insert(1, "    flash_buffer(buffer);".into());
        assert!(conflict(&m, "调用 flosh_buffer").is_none());
    }

    #[test]
    fn only_a_doubled_initial_on_the_entry_symbol_crosses_the_prefix_boundary() {
        let mut m = fixture();
        m.symbol = "flush_buffer".into();
        m.code = vec!["void flush_buffer(void) { drain_queue(); }".into()];
        assert!(conflict(&m, "fflush_buffer 是本节入口。").is_some());
        assert!(conflict(&m, "xflush_buffer ddrain_queue flush_buffer").is_none());
        let mut m = fixture();
        m.symbol = "flush_buffer".into();
        m.code = vec!["void flush_buffer(void) { fflush_buffer(); }".into()];
        assert!(conflict(&m, "fflush_buffer").is_none());
    }

    #[test]
    fn qualified_siblings_and_type_suffixes_are_not_corrections() {
        let mut m = fixture();
        m.code
            .insert(1, "    cache_bin_t *bin = tcache_bin_info[i];".into());
        assert!(conflict(&m, "cache_bin_info（缓存箱信息）").is_none());
        assert!(conflict(&m, "cache_bin_s 是结构体名称。").is_none());
        assert!(conflict(&m, "tcache_bin_inof").is_some());
    }

    #[test]
    fn ignore_comment_and_string_candidates_and_accept_exact_supplemental_names() {
        let mut m = fixture();
        m.code.insert(
            1,
            "    /* header_t header; */ log(\"write_output\");".into(),
        );
        m.field_evidence = Some(json!([{"header":{"field":{"code":"int bufferl;"}}}]));
        m.calculation_origins = Some(json!({"definition":{"code":"void fluhs_buffer(void);"}}));
        assert!(conflict(&m, "headerl write_ouptut bufferl fluhs_buffer").is_none());
        assert!(conflict(&m, "flush_bufer").is_some());
        // The lazy syntax index must not affect evidence digests.
        assert!(json!(m).get("identifiers").is_none());
    }

    #[test]
    fn mixed_script_source_names_require_unique_evidence_at_field_scope() {
        let mut m = fixture();
        m.code = vec!["void allocate(bool *cache_success) {}".into()];
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        for wrong in [
            "c\u{441}uccess",
            "cache_su\u{441}cess",
            "cach\u{435}_success",
        ] {
            draft.explanation = format!("参数{wrong}是输出参数。");
            let feedback = article_contract::check_submission(&draft, &m)
                .unwrap_err()
                .rejection();
            assert!(
                feedback.contains("cache_success") && feedback.contains(wrong),
                "{feedback}"
            );
            assert!(article_repair::targets(&feedback)
                .unwrap()
                .iter()
                .any(|k| k == "explanation"));
        }
        assert!(conflict(&m, "参数cache_success与 α 值，пример текста。").is_none());
        let mut m = fixture();
        m.code = vec!["void f(bool *cache_success, bool *call_success) {}".into()];
        assert!(conflict(&m, "c\u{441}uccess").is_none());
        let mut m = fixture();
        m.code = vec!["void f(bool *cache_success) {}".into()];
        m.field_evidence = Some(json!({"code":"bool *c\u{441}uccess;"}));
        assert!(conflict(&m, "c\u{441}uccess").is_none());
    }

    #[test]
    fn old_glossary_and_new_notes_are_checked_at_field_scope() {
        let m = fixture();
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        draft
            .terms
            .insert("缓冲区".into(), "bufferl 中保存数据。".into());
        draft
            .terms
            .insert("fluhs_buffer".into(), "写入缓冲内容。".into());
        draft.notes.insert(43, "调用 flush_bufer。".into());
        draft.explanation = "使用 bufferl 缓冲数据。".into();
        let feedback = article_contract::check_submission(&draft, &m)
            .unwrap_err()
            .rejection();
        let targets = article_repair::targets(&feedback).unwrap();
        for key in [
            "terms.缓冲区",
            "terms.fluhs_buffer",
            "notes.43",
            "explanation",
        ] {
            assert!(targets.iter().any(|k| k == key), "{feedback}");
        }
        assert!(!targets.contains(&"terms.指针".to_string()));
        let keys = vec!["explanation".to_string()];
        assert!(
            argument_paths::references::review_conflict(
                &m,
                "explanation：原文 bufferl 应为 buffer",
                &keys
            )
            .is_none()
        );
        assert!(
            argument_paths::references::review_conflict(
                &m,
                "explanation：改为：使用 bufferl 缓冲数据。",
                &keys
            )
            .is_some()
        );
    }
}
