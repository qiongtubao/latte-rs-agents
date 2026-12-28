//! Parse only explicit statements about one call. Evidence for the primary
//! example and the contrast is selected by the same ordered arguments.
use super::*;

#[derive(Clone, Copy)]
enum Assertion<'a> {
    Binding(&'a str, i32),
    Guard(Option<usize>, bool),
    Return(Option<usize>, i32),
}

struct Claim<'a> {
    text: &'a str,
    name: &'a str,
    inputs: &'a str,
    args: Vec<i32>,
    assertion: Assertion<'a>,
}

impl<'a> Claim<'a> {
    fn parse(sentence: &str, clause: &'a str) -> Option<Self> {
        static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"^(?:对照调用|调用函数|调用)?\s*`?(?P<name>[a-zA-Z_][a-zA-Z_0-9]*)\s*\((?P<args>[^()]{0,96})\)`?\s*(?:时\s*，?\s*)?",
                r"(?:的?\s*(?:形参|参数)\s*(?P<param>[a-zA-Z_][a-zA-Z_0-9]*)\s*(?:为|是|=)\s*(?P<value>-?[0-9]+)",
                r"|(?:在第\s*(?P<line>[1-9][0-9]{0,8})\s*行\s*)?",
                r"(?:的?\s*if\s*条件(?:为|是)\s*(?P<taken>真|假|true|false)",
                r"|(?:(?:会|直接|应当|应该|应|将)?返回(?:值为|值是)?|的返回值(?:为|是))\s*(?P<result>-?[0-9]+|true|false)))\s*(?:$|，)"
            )).unwrap()
        });
        let hit = CLAIM.captures(clause.trim_start())?;
        let text = hit.get(0)?.as_str().trim_end_matches('，').trim_end();
        if sentence.contains('`')
            && (text.matches('`').count() != 2 || sentence.matches('`').count() != 2)
        {
            return None;
        }
        let name = hit.name("name")?.as_str();
        let inputs = hit.name("args")?.as_str().trim();
        let args = if inputs.is_empty() {
            Vec::new()
        } else {
            inputs
                .split(',')
                .map(|s| literal(s.trim()))
                .collect::<Option<_>>()?
        };
        let line = hit.name("line").and_then(|n| n.as_str().parse().ok());
        let assertion = if let Some(param) = hit.name("param") {
            Assertion::Binding(param.as_str(), literal(&hit["value"])?)
        } else if let Some(taken) = hit.name("taken") {
            Assertion::Guard(line, matches!(taken.as_str(), "真" | "true"))
        } else {
            Assertion::Return(line, literal(&hit["result"])?)
        };
        Some(Self {
            text,
            name,
            inputs,
            args,
            assertion,
        })
    }

    fn conflict(&self, m: &Material) -> Option<String> {
        // Preserve the more detailed trace when the complete call chain is
        // locally evaluable, including calls outside the two pinned examples.
        if let Assertion::Return(stated_line, claimed) = self.assertion {
            let mut proof = Proof {
                material: m,
                helpers: &[],
                remaining: 6,
                trace: None,
                exits: Vec::new(),
            };
            if let Some(value) = proof.call(self.name, &self.args, None) {
                let wrong_line = stated_line.is_some_and(|line| {
                    proof
                        .exits
                        .last()
                        .is_some_and(|(span, _)| !span.contains(&line))
                });
                if !wrong_line && value == claimed {
                    return None;
                }
                let trace = proof
                    .exits
                    .into_iter()
                    .map(|(_, description)| description)
                    .collect::<Vec<_>>()
                    .join("，");
                return Some(format!(
                    "按固定源码推演，{trace}。请核对“{}”的返回值和位置。",
                    self.text
                ));
            }
        }
        let Some(worked_example::Proof::Branch(prediction)) = &m.branch_prediction else {
            return None;
        };
        if m.experiment.is_some()
            || self.name != m.symbol
            || self.inputs.contains("true")
            || self.inputs.contains("false")
        {
            return None;
        }
        let case = prediction.known_case(self.name, &self.args)?;
        let expected = match self.assertion {
            Assertion::Binding(param, stated) => {
                let value = case.binding(param)?;
                if value == i64::from(stated) {
                    return None;
                }
                format!("的形参 {param}={value}")
            }
            Assertion::Guard(line, stated) => {
                if line.is_some_and(|n| n != case.guard_line) || stated == case.taken {
                    return None;
                }
                let truth = if case.taken { "真" } else { "假" };
                format!(
                    "在 {}:{} 的 if 条件为{truth}",
                    m.source_path, case.guard_line
                )
            }
            Assertion::Return(line, stated) => {
                // A literal return may span several lines. Only contradict a
                // position when it identifies the other proven exit.
                let opposite = line.is_some_and(|n| {
                    n != case.return_line
                        && prediction
                            .return_sites()
                            .is_some_and(|sites| n == sites.early || n == sites.terminal)
                });
                if !opposite && stated == case.result {
                    return None;
                }
                format!(
                    "在 {}:{} 返回 {}",
                    m.source_path, case.return_line, case.result
                )
            }
        };
        Some(format!(
            "按固定源码推演，{}({}) {expected}。请核对“{}”。",
            self.name, self.inputs, self.text
        ))
    }
}

pub(in crate::code2book) fn conflict(m: &Material, text: &str) -> Option<String> {
    if let Some(reason) = comparison::conflict(m, text) {
        return Some(reason);
    }
    if !text.contains('(')
        || !(text.contains("返回")
            || (m.branch_prediction.is_some()
                && (text.contains("参数") || text.contains("形参") || text.contains("if"))))
    {
        return None;
    }
    text.split(['。', '；', ';', '\n'])
        .filter(|s| {
            !s.contains(['？', '?', '“', '”', '「', '」', '"'])
                && !["假设", "假如", "如果", "若把", "若将"]
                    .iter()
                    .any(|word| s.contains(word))
        })
        .find_map(|s| {
            // Keep the following clause available for “调用 f(...) 时，形参 …”.
            std::iter::once(s)
                .chain(s.match_indices('，').map(|(i, c)| &s[i + c.len()..]))
                .find_map(|clause| Claim::parse(s, clause)?.conflict(m))
        })
}
