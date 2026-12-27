//! A lower bound from pinned definitions, never a build or runtime inventory.
use super::*;
mod arity;
mod prerequisite;
pub(in crate::code2book) use prerequisite::external_calls;
mod rust;
mod signature;
pub(in crate::code2book) use arity::signature_conflict;
pub(in crate::code2book) use signature::Signature;

pub(in crate::code2book) fn reachable<'a>(
    cwd: &Path,
    revision: &str,
    root: &Source,
    raw: &str,
    sources: impl Iterator<Item = &'a Source>,
    signatures: &mut BTreeMap<String, Signature>,
) -> Option<Vec<String>> {
    let lang = graph_language(&root.path).ok()?;
    let sites = symbols::index(lang, raw).ok()?;
    defining_site(&sites, root)?;
    let mut paths = Paths::new(cwd, revision);
    let mut targets = BTreeMap::new();
    if lang == "c" {
        for s in sources {
            // Different excerpts from one function are a single candidate.
            targets
                .entry(s.symbol.as_str())
                .and_modify(|slot: &mut Option<&Source>| {
                    if slot.is_some_and(|prev| prev.path != s.path) {
                        *slot = None;
                    }
                })
                .or_insert(Some(s));
        }
    }
    let mut modules =
        (lang == "rust").then(|| rust::Modules::new(cwd, revision, &root.path, raw, sites.clone()));
    let mut queue = vec![(root.symbol.clone(), root.path.clone(), sites)];
    let mut cursor = 0;
    let mut budget = 64;
    while cursor < queue.len() && queue.len() < 12 {
        let (name, path, index) = queue[cursor].clone();
        cursor += 1;
        let mut defs = index
            .iter()
            .filter(|s| s.kind == Kind::Definition && s.name == name);
        let def = defs.next()?;
        if defs.next().is_some() {
            return None;
        }
        for call in index.iter().filter(|s| def.contains_call(s)) {
            if budget == 0 || queue.len() >= 12 {
                break;
            }
            budget -= 1;
            if let Some(modules) = &mut modules {
                if let Some((target, sites)) =
                    modules.target(&path, def, call, (cursor == 1).then_some(&mut *signatures))
                {
                    if !queue
                        .iter()
                        .any(|(name, file, _)| name == &call.name && file == &target)
                    {
                        queue.push((call.name.clone(), target, sites));
                    }
                }
                continue;
            }
            if queue.iter().any(|(known, _, _)| known == &call.name) {
                continue;
            }
            let mut local = index
                .iter()
                .filter(|s| s.kind == Kind::Definition && s.name == call.name);
            if local.next().is_some() {
                if local.next().is_none() {
                    queue.push((call.name.clone(), path.clone(), index.clone()));
                }
                continue;
            }
            // Cross-file edges require a language-specific linkage check.
            let Some(Some(target)) = targets.get(call.name.as_str()) else {
                continue;
            };
            if target.path == path
                || paths
                    .linked(&target.path, &call.name, &path)
                    .and_then(|link| link.at(call.start))
                    .is_none()
            {
                continue;
            }
            let file = paths.by_path(&target.path)?;
            if defining_site(&file.sites, target).is_some() {
                queue.push((call.name.clone(), target.path.clone(), file.sites.clone()));
            }
        }
    }
    if queue.len() < 2 {
        return None;
    }
    Some(
        queue
            .iter()
            .map(|(name, path, _)| {
                if queue
                    .iter()
                    .any(|(other, file, _)| other == name && file != path)
                {
                    format!("{path}::{name}")
                } else {
                    name.clone()
                }
            })
            .collect(),
    )
}

pub(in crate::code2book) fn conflict(names: &[String], text: &str) -> Option<String> {
    if names.len() < 2 || !text.contains("函数") {
        return None;
    }
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        let scope = "(?:程序|项目|工程)";
        let count = r"(?:只有|仅有|仅含|只包含|仅包含|共有|共包含|总共有|一共有|只定义了|仅定义了)\s*([0-9]+|[一二两三四五六七八九十])\s*个函数";
        regex::Regex::new(&format!(r"(?:(?:整个|这个|这份|该|本)?{scope}(?:中|里)?\s*{count}|(?:一份|一个|这份|这个){count}的{scope})")).unwrap()
    });
    for sentence in text.split_inclusive(['。', '！', '？', '?', '!', '\n']) {
        if sentence.ends_with(['？', '?']) {
            continue;
        }
        for hit in CLAIM.captures_iter(sentence) {
            let span = hit.get(0)?;
            let prefix = sentence[..span.start()]
                .rsplit(['，', ',', '：'])
                .next()?
                .trim_end();
            if [
                "如果",
                "假如",
                "假设",
                "假定",
                "并非",
                "不是",
                "不能说",
                "并不代表",
                "“",
                "「",
                "是否",
                "若",
            ]
            .iter()
            .any(|s| prefix.contains(s))
            {
                continue;
            }
            let suffix = sentence[span.end()..].trim_start();
            if !suffix.is_empty()
                && !suffix.starts_with(['。', '！', '，', ',', '：', ':', '、', '；', '（', '('])
                && !(hit.get(2).is_some() && suffix.starts_with("为例"))
            {
                continue;
            }
            let n = hit.get(1).or_else(|| hit.get(2))?.as_str();
            let claimed = match n {
                "两" => 2,
                _ => n.parse::<usize>().ok().or_else(|| {
                    "一二三四五六七八九十"
                        .chars()
                        .position(|ch| n.starts_with(ch))
                        .map(|i| i + 1)
                })?,
            };
            if claimed < names.len() {
                return Some(format!(
                    "固定版本的静态调用关系中至少可定位 {} 个不同函数（{}），不能断言整个程序只有 {claimed} 个。请说明本篇关注的函数",
                    names.len(),
                    names.join("、")
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn source(path: &str, name: &str, line: usize) -> Source {
        Source {
            path: path.into(),
            symbol: name.into(),
            start: line,
            end: line,
            definition: None,
        }
    }

    #[test]
    fn only_follow_unique_linked_pinned_definitions() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        let raw = "extern int decode(int);\nint parse(void){return decode(7);}\nint run(void){return parse()+parse();}\nint unrelated(void){return 0;}\n";
        for (path, text) in [
            ("entry.c", raw),
            ("codec.c", "int decode(int x){return x;}"),
            ("private.c", "static int decode(int x){return x;}"),
        ] {
            std::fs::write(cwd.join(path), text).unwrap();
        }
        git(cwd, &["add", "."]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        std::fs::write(cwd.join("codec.c"), "").unwrap();
        let root = source("entry.c", "run", 3);
        let codec = source("codec.c", "decode", 1);
        let private = source("private.c", "decode", 1);
        let check = |sources: Vec<&Source>| {
            reachable(
                cwd,
                rev.trim(),
                &root,
                raw,
                sources.into_iter(),
                &mut BTreeMap::new(),
            )
            .unwrap()
        };
        assert_eq!(check(vec![&codec, &codec]), ["run", "parse", "decode"]);
        assert_eq!(check(vec![&private]), ["run", "parse"]);
        assert_eq!(check(vec![&codec, &private]), ["run", "parse"]);
        assert_eq!(check(vec![]), ["run", "parse"]);
    }

    #[test]
    fn recursive_calls_do_not_inflate_the_lower_bound() {
        let raw = "fn visit() { visit(); }\nfn collect() { visit(); }";
        let names = reachable(
            Path::new("."),
            "",
            &source("lib.rs", "collect", 2),
            raw,
            std::iter::empty(),
            &mut BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(names, ["collect", "visit"]);
    }

    #[test]
    fn restrict_counts_to_explicit_global_assertions() {
        let names = ["start".into(), "parse".into(), "read".into()];
        for bad in [
            "本篇以一份只有两个函数的程序为例：从入口出发。",
            "整个项目共有 2 个函数。",
            "这个程序只有一个函数",
        ] {
            assert!(conflict(&names, bad).unwrap().contains("至少可定位 3"));
        }
        for ok in [
            "本篇只讲两个函数。",
            "整个程序只有两个函数吗？",
            "整个程序只有两个函数？",
            "假设程序只有两个函数。",
            "并非整个项目只有两个函数。",
            "程序只有两个函数调用 read。",
            "程序共有三个函数。",
            "程序共有十个函数。",
            "入口文件只有两个函数。",
        ] {
            assert_eq!(conflict(&names, ok), None, "{ok}");
        }
    }
}
