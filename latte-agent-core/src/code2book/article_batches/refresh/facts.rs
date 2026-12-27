//! Separate individual source facts from the definition, decision and call
//! structure that gives them meaning. A changed structure is a cache miss.
use super::*;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Kind {
    Write {
        parameter: String,
        value: bool,
        result: String,
    },
    Declaration(String),
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Fact {
    owner: (usize, usize, usize),
    path: String,
    kind: Kind,
    start: u64,
    end: u64,
}

impl Fact {
    fn write(
        owner: (usize, usize, usize),
        hop: &Value,
        exit: &Value,
        terminal: bool,
    ) -> Option<Self> {
        let start = exit["line"].as_u64()?;
        let end = exit["returned"].as_u64()?;
        if start == 0 || end < start {
            return None;
        }
        Some(Self {
            owner,
            path: hop["path"].as_str()?.into(),
            start,
            end,
            kind: Kind::Write {
                parameter: hop["parameter"].as_str()?.into(),
                value: if terminal {
                    false
                } else {
                    exit["value"].as_bool()?
                },
                result: if terminal {
                    "NULL".into()
                } else {
                    exit["result"].as_str()?.into()
                },
            },
        })
    }
}

struct Index {
    structure: Value,
    facts: BTreeSet<Fact>,
}

impl Index {
    fn read(material: &Value) -> Option<Self> {
        let mut structure = json!({
            "steps":material["calculation_steps"], "locals":material["callee_locals"]
        });
        let mut facts = BTreeSet::new();
        for (i, guide) in structure["steps"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(decisions) = guide.pointer_mut("/definition/decisions") else {
                continue;
            };
            for (j, decision) in decisions.as_array_mut()?.iter_mut().enumerate() {
                let Some(chain) = decision.pointer_mut("/assignment/null_exit") else {
                    continue;
                };
                let hops = chain.as_array_mut()?;
                let count = hops.len();
                for (k, hop) in hops.iter_mut().enumerate() {
                    let owner = (i, j, k);
                    if let Some(exits) = hop.as_object_mut()?.remove("other_exits") {
                        if k + 1 != count {
                            return None;
                        }
                        let mut previous_line = 0;
                        for exit in exits.as_array()? {
                            let fact = Fact::write(owner, hop, exit, false)?;
                            if exit.as_object()?.len() != 4 || fact.start < previous_line {
                                return None;
                            }
                            previous_line = fact.start;
                            if !facts.insert(fact) {
                                return None;
                            }
                        }
                    }
                    // Only the terminal hop actually stores false and returns
                    // NULL. Intermediate rows forward a pointer and a result.
                    if k + 1 == count && !facts.insert(Fact::write(owner, hop, hop, true)?) {
                        return None;
                    }
                }
            }
        }
        for (i, local) in structure["locals"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(names) = local.as_object_mut()?.remove("declarations") else {
                continue;
            };
            for (name, row) in names.as_object()? {
                let line = row.as_u64()?;
                if !(local["start"].as_u64()?..=local["end"].as_u64()?).contains(&line) {
                    return None;
                }
                facts.insert(Fact {
                    owner: (i, 0, 0),
                    path: local["path"].as_str()?.into(),
                    kind: Kind::Declaration(name.clone()),
                    start: line,
                    end: line,
                });
            }
        }
        Some(Self { structure, facts })
    }
}

pub(super) struct Delta {
    removed: Vec<Fact>,
    retained: BTreeSet<Fact>,
}

impl Delta {
    pub(super) fn between(previous: &Value, current: &Value) -> Option<Self> {
        let old = Index::read(previous)?;
        let new = Index::read(current)?;
        if old.structure != new.structure || !new.facts.is_subset(&old.facts) {
            return None;
        }
        let removed: Vec<_> = old.facts.difference(&new.facts).cloned().collect();
        if removed.is_empty()
            || removed.iter().any(|a| {
                old.facts
                    .iter()
                    .any(|b| a != b && a.start <= b.end && b.start <= a.end)
            })
        {
            return None;
        }
        Some(Self {
            removed,
            retained: new.facts,
        })
    }

    pub(super) fn lines(&self, draft: &Draft) -> Option<BTreeSet<u64>> {
        let text = compact(draft).ok()?;
        let mut rows = BTreeSet::new();
        for fact in &self.removed {
            // A name can be used without a line reference. Do not silently
            // carry text about a declaration we can no longer locate.
            if let Kind::Declaration(name) = &fact.kind {
                if crate::learn_cite::contains_word(&text, name) {
                    return None;
                }
            }
            rows.extend([fact.start, fact.end]);
        }
        Some(rows)
    }

    // Only collapse an explicit pair of interchangeable citations. Do not
    // change the assertion, infer an alternative, or search a different file.
    pub(super) fn reduce_alternatives(&self, text: &mut String) {
        static PAIR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"(?:^|[\s，。：；])(?:执行到|见)?\s*([a-zA-Z0-9_./-]+)\s+",
                r"(第\s*([0-9]+)\s*至\s*([0-9]+)\s*行)\s*或\s*",
                r"(第\s*([0-9]+)\s*至\s*([0-9]+)\s*行)",
                r"时(?:先)?把\s*\*([a-zA-Z_][a-zA-Z_0-9]*)\s*设为\s*(true|false)\b"
            ))
            .unwrap()
        });
        let edits = PAIR
            .captures_iter(text)
            .filter_map(|c| {
                let first = (c[3].parse().ok()?, c[4].parse().ok()?);
                let second = (c[6].parse().ok()?, c[7].parse().ok()?);
                let gone = self
                    .removed
                    .iter()
                    .find(|f| f.path == c[1] && [first, second].contains(&(f.start, f.end)))?;
                let Kind::Write {
                    parameter, value, ..
                } = &gone.kind
                else {
                    return None;
                };
                if parameter != &c[8] || *value != (&c[9] == "true") {
                    return None;
                }
                let mut other = gone.clone();
                let remove_first = (gone.start, gone.end) == first;
                (other.start, other.end) = if remove_first { second } else { first };
                if !self.retained.contains(&other) {
                    return None;
                }
                Some(if remove_first {
                    c.get(2)?.start()..c.get(5)?.start()
                } else {
                    c.get(2)?.end()..c.get(5)?.end()
                })
            })
            .collect::<Vec<_>>();
        for range in edits.into_iter().rev() {
            text.replace_range(range, "");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOP: &str = "/calculation_steps/1/definition/decisions/1/assignment/null_exit/0";

    fn inputs() -> (Value, Value) {
        let current = json!({"calculation_steps":[{},{"definition":{"decisions":[{},
            {"assignment":{"null_exit":[{"path":"lib.c","parameter":"ok","line":50,"returned":51}]}}
        ]}}]});
        let mut old = current.clone();
        old.pointer_mut(HOP).unwrap()["other_exits"] = json!([
            {"line":30,"returned":31,"value":false,"result":"NULL"}
        ]);
        (old, current)
    }

    #[test]
    fn last_optional_exit_in_later_decision_requires_matching_write() {
        let (old, current) = inputs();
        let delta = Delta::between(&old, &current).unwrap();
        let pair = "执行到 lib.c 第 30 至 31 行或第 50 至 51 行时先把 *ok 设为 false。";
        for wrong in [
            pair.replace("lib.c", "other.c"),
            pair.replace("*ok", "*other"),
            pair.replace("false", "true"),
            pair.replace("51", "52"),
            pair.replace("设为", "改为"),
        ] {
            let mut text = wrong.clone();
            delta.reduce_alternatives(&mut text);
            assert_eq!(text, wrong);
        }
        let mut text = pair.to_owned();
        delta.reduce_alternatives(&mut text);
        assert_eq!(text, "执行到 lib.c 第 50 至 51 行时先把 *ok 设为 false。");
        let mut changed = old.clone();
        changed.pointer_mut(HOP).unwrap()["other_exits"][0]["result"] = json!("item");
        let mut text = pair.to_owned();
        Delta::between(&changed, &current)
            .unwrap()
            .reduce_alternatives(&mut text);
        assert_eq!(text, pair);
    }

    #[test]
    fn same_file_and_value_in_a_different_decision_are_not_interchangeable() {
        let (mut old, mut current) = inputs();
        for input in [&mut old, &mut current] {
            input["calculation_steps"][1]["definition"]["decisions"][0] = json!({"assignment":{"null_exit":[{"path":"lib.c","parameter":"ok","line":70,"returned":71}]}});
        }
        let pair = "执行到 lib.c 第 30 至 31 行或第 70 至 71 行时先把 *ok 设为 false。";
        let mut text = pair.to_owned();
        Delta::between(&old, &current)
            .unwrap()
            .reduce_alternatives(&mut text);
        assert_eq!(text, pair);
    }

    #[test]
    fn reject_additions_structure_changes_and_ambiguous_ranges() {
        let (mut old, current) = inputs();
        assert!(Delta::between(&current, &old).is_none());
        let mut changed = current.clone();
        changed.pointer_mut(HOP).unwrap()["parameter"] = json!("another");
        assert!(Delta::between(&old, &changed).is_none());
        old.pointer_mut(HOP).unwrap()["other_exits"][0]["extra"] = json!(1);
        assert!(Delta::between(&old, &current).is_none());
        let (mut old, current) = inputs();
        old.pointer_mut(HOP).unwrap()["other_exits"][0]["returned"] = json!(50);
        assert!(Delta::between(&old, &current).is_none());
    }

    #[test]
    fn removed_declaration_must_be_unused() {
        let current = json!({"callee_locals":[{"path":"lib.c","start":10,"end":19}]});
        let mut old = current.clone();
        old["callee_locals"][0]["declarations"] = json!({"obsolete_var":13});
        let delta = Delta::between(&old, &current).unwrap();
        let vars = article_repair::tests::fixture();
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        assert_eq!(delta.lines(&draft), Some(BTreeSet::from([13])));
        draft.explanation = "检查 obsolete_var。".into();
        assert!(delta.lines(&draft).is_none());
    }
}
