//! Necessary past branch outcomes, never assertions about current variable values.
use super::*;

type Outcomes = BTreeMap<usize, bool>;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Call {
    requires: Outcomes,
    callee: String,
    returns: bool,
}

pub(in crate::code2book) fn path_note(m: &Material, line: usize) -> Option<String> {
    let guide = m.calculation_steps.first()?;
    if guide.function != m.symbol {
        return None;
    }
    let call = guide.definition.as_ref()?.paths.get(&line)?;
    let history = call
        .requires
        .iter()
        .map(|(row, taken)| {
            let outcome = if *taken { "成立" } else { "未成立" };
            format!("第 {row} 行的条件{outcome}")
        })
        .collect::<Vec<_>>()
        .join("，");
    let exit = if call.returns {
        "，并将调用结果直接返回"
    } else {
        ""
    };
    Some(format!(
        "执行到本行之前，{history}。本行调用 {}{exit}。",
        call.callee
    ))
}

pub(super) fn collect(raw: &str, body: Node<'_>, source: &Source) -> Option<BTreeMap<usize, Call>> {
    let mut scan = Scan {
        raw,
        source,
        calls: BTreeMap::new(),
        guards: std::collections::BTreeSet::new(),
    };
    scan.walk(body, Outcomes::new(), 0).ok()?;
    Some(scan.calls)
}

struct Scan<'a> {
    raw: &'a str,
    source: &'a Source,
    calls: BTreeMap<usize, Call>,
    guards: std::collections::BTreeSet<usize>,
}

impl Scan<'_> {
    // None is a terminating path. Err discards all evidence for unsupported flow.
    fn walk(
        &mut self,
        n: Node<'_>,
        mut facts: Outcomes,
        depth: usize,
    ) -> Result<Option<Outcomes>, ()> {
        if depth > 32 {
            return Err(());
        }
        match n.kind() {
            "compound_statement" | "else_clause" => {
                for child in argument_paths::children(n).ok_or(())? {
                    let Some(next) = self.walk(child, facts, depth + 1)? else {
                        return Ok(None);
                    };
                    facts = next;
                }
            }
            "if_statement" => {
                let line = n.start_position().row + 1;
                if !self.guards.insert(line)
                    || n.child_by_field_name("condition")
                        .ok_or(())?
                        .end_position()
                        .row
                        + 1
                        != line
                {
                    return Err(());
                }
                facts.insert(line, true);
                let yes = self.walk(
                    n.child_by_field_name("consequence").ok_or(())?,
                    facts.clone(),
                    depth + 1,
                )?;
                facts.insert(line, false);
                let no = match n.child_by_field_name("alternative") {
                    Some(other) => self.walk(other, facts, depth + 1)?,
                    None => Some(facts),
                };
                return Ok(match (yes, no) {
                    (Some(mut a), Some(b)) => {
                        a.retain(|row, value| b.get(row) == Some(value));
                        Some(a)
                    }
                    (a, b) => a.or(b),
                });
            }
            "return_statement" | "expression_statement" => {
                let returns = n.kind() == "return_statement";
                let line = n.start_position().row + 1;
                if self.calls.len() < 8
                    && line >= self.source.start
                    && n.end_position().row < self.source.end
                    && facts.values().any(|taken| !taken)
                {
                    if let Some(callee) = self.direct_call(n) {
                        self.calls.insert(
                            line,
                            Call {
                                requires: facts.clone(),
                                callee,
                                returns,
                            },
                        );
                    }
                }
                if returns {
                    return Ok(None);
                }
            }
            "declaration" | "comment" => (),
            _ => return Err(()),
        }
        Ok(Some(facts))
    }

    fn direct_call(&self, n: Node<'_>) -> Option<String> {
        if !self.raw[..n.start_byte()]
            .rsplit('\n')
            .next()?
            .trim()
            .is_empty()
            || !self.raw[n.end_byte()..]
                .split('\n')
                .next()?
                .trim()
                .is_empty()
        {
            return None;
        }
        let children = argument_paths::children(n)?;
        let [call] = children.as_slice() else {
            return None;
        };
        let name = call.child_by_field_name("function")?;
        if call.kind() != "call_expression"
            || name.kind() != "identifier"
            || name.start_position().row != n.start_position().row
        {
            return None;
        }
        fragment(self.raw, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn material(raw: &str) -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 3;
        m.symbol = "choose".into();
        m.code = raw.lines().skip(2).map(str::to_owned).collect();
        let end = raw.lines().count();
        let src = Source {
            symbol: m.symbol.clone(),
            path: "a.c".into(),
            start: 3,
            end,
            definition: Some(Definition { start: 1, end }),
        };
        include(raw, &src, &mut m);
        decode(&compact(&m).unwrap()).unwrap()
    }

    #[test]
    fn early_returns_constrain_calls_only_until_merge() {
        let m = material(
            "int choose(int n) {
 if (outer) {
  if (!n) return 0;
  if (bad) {
   /* fallback */
   return fallback(
    n);
  }
  clean(n);
 }
 after();
 return 1;
}",
        );
        let fallback = review_calls::call_note(&m, 6).unwrap();
        assert_eq!(fallback,"执行到本行之前，第 2 行的条件成立，第 3 行的条件未成立，第 4 行的条件成立。本行调用 fallback，并将调用结果直接返回。");
        let clean = review_calls::call_note(&m, 9).unwrap();
        assert!(clean.contains("第 4 行的条件未成立。本行调用 clean。"));
        for (line, note) in [(6, fallback), (9, clean)] {
            assert_eq!(article_contract::note_error(&m, line, &note), None);
            assert!(article_contract::ArticleContract::fixed_note(
                &m,
                line,
                &json!(note)
            ));
            assert!(article_contract::note_error(&m, line, "这里是条件判断。").is_some());
        }
        assert!(path_note(&m, 7).is_none());
        assert!(path_note(&m, 11).is_none());
    }

    #[test]
    fn both_live_branches_drop_only_their_distinct_facts() {
        let raw = "int choose(int n) {
 if (!n) return 0;
 if (n > 1) {
  n--;
 } else {
  clean(n);
 }
 after();
 return 1;
}";
        let m = material(raw);
        assert!(path_note(&m, 6).unwrap().contains("第 3 行的条件未成立"));
        assert_eq!(
            path_note(&m, 8).unwrap(),
            "执行到本行之前，第 2 行的条件未成立。本行调用 after。"
        );
        for other in [
            raw.replace("after();", "after(); other();"),
            raw.replace("n--;", "while(n) n--;"),
            raw.replace("n--;", "goto done;")
                .replace("return 1;", "done: return 1;"),
            raw.replace("if (!n) return 0;", "if (!n) return 0; if (n) return 1;"),
        ] {
            assert!(path_note(&material(&other), 8).is_none());
        }
    }
}
