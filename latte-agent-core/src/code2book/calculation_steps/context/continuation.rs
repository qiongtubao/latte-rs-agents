//! Reaching a later if evaluates its predicate. Entry to its body still
//! requires the true edge, even if a previous return was skipped.
use super::*;

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Join {
    Structured(Guard),
    Legacy(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Guard {
    pub prior: usize,
    pub prior_end: usize,
    pub tail_guard: Option<usize>,
    pub guard: usize,
    pub condition: String,
    pub body_start: usize,
    pub body_end: usize,
}

impl Join {
    pub(super) fn note(&self) -> String {
        match self {
            Self::Legacy(text) => text.clone(),
            Self::Structured(g) => format!(
                "第 {} 行的分支在第 {} 行结束。无论跳过该分支，还是进入后正常走出，只要后续顺序语句正常完成，都会到达本行。{}",
                g.prior, g.prior_end, g.gate()
            ),
        }
    }
}

pub(super) fn after(m: &Material, line: usize) -> Option<&Guard> {
    let guide = m.calculation_steps.first()?;
    if guide.function != m.symbol {
        return None;
    }
    let mut matches =
        guide
            .definition
            .as_ref()?
            .join_notes
            .values()
            .filter_map(|join| match join {
                Join::Structured(g) if g.tail_guard == Some(line) => Some(g),
                _ => None,
            });
    let guard = matches.next()?;
    matches.next().is_none().then_some(guard)
}

impl Guard {
    fn gate(&self) -> String {
        let range = if self.body_start == self.body_end {
            format!("第 {} 行", self.body_start)
        } else {
            format!("第 {} 至 {} 行", self.body_start, self.body_end)
        };
        format!(
            "第 {} 行判断 {}，条件成立才进入{range}的分支体，否则跳过该分支体。",
            self.guard, self.condition
        )
    }

    pub(super) fn explanation(&self, skipped: usize) -> String {
        format!(
            "跳过第 {skipped} 行的返回语句后，若中间语句正常完成，还要继续判断。{}",
            self.gate()
        )
    }

    // Only check claims tied to this exact branch. A conditionally
    // qualified entry or a statement about reaching the guard is valid.
    pub(super) fn conflict(&self, plain: &str) -> Option<String> {
        static EXEC: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"(?:^|[，,：:])(?:接着|继续|就|再|必然|一定)?(?:执行|进入)",
                r"(?:第[0-9]+行的[^，,；。]{1,48}?(?:和|以及|及))?",
                r"第([0-9]+)行(?:起|开始)?的([\p{Han}a-zA-Z_0-9]{0,20})分支(?:体)?(?:$|[，,])"
            ))
            .unwrap()
        });
        static BODY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"第([0-9]+)行(?:的条件)?(?:成立|执行后)[，,]?(?:就会|必然|一定会|直接)执行第([0-9]+)行(?:$|[，,])").unwrap()
        });
        if BODY.captures_iter(plain).any(|c| {
            c[1].parse::<usize>().ok() == self.tail_guard
                && c[2]
                    .parse::<usize>()
                    .is_ok_and(|line| (self.body_start..=self.body_end).contains(&line))
        }) {
            return Some(self.gate());
        }
        for c in EXEC.captures_iter(plain) {
            if c[1].parse() != Ok(self.guard) || c[2].contains("判断") {
                continue;
            }
            let before = &plain[..c.get(0)?.start()];
            if !before.contains("跳过") || !before.contains("返回") {
                continue;
            }
            if before
                .rsplit_once("返回")
                .is_some_and(|(_, tail)| tail.contains(['若', '当', '如', '才', '且']))
            {
                continue;
            }
            return Some(format!("请区分到达判断语句和进入分支体。{}", self.gate()));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW: &str = "int choose(int n) {
 if (n) {
  bool ready;
  load(&ready);
  if (ready == false) {
   return 0;
  }
 }
 check(n);
 if (extra(n)) {
  work(n);
 }
 return 1;
}";
    fn material(raw: &str) -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.symbol = "choose".into();
        m.start_line = 4;
        m.code = raw.lines().skip(3).take(9).map(str::to_owned).collect();
        m.question = "如何判断 ready？".into();
        m.coverage = Some(
            serde_json::from_value(
                json!({"condition":"调用加载操作","observe":"读取 ready","stages":["state"]}),
            )
            .unwrap(),
        );
        let src = Source {
            symbol: m.symbol.clone(),
            path: "a.c".into(),
            start: 4,
            end: 12,
            definition: Some(Definition { start: 1, end: 14 }),
        };
        include(raw, &src, &mut m);
        decode(&compact(&m).unwrap()).unwrap()
    }

    #[test]
    fn skipping_return_reaches_a_guard_but_does_not_select_its_body() {
        let m = material(RAW);
        let (result, reason, proof) = prediction(&m).unwrap();
        let input = &m.coverage.as_ref().unwrap().condition;
        assert_eq!(proof["continuation"]["guard"], 10);
        assert_eq!(proof["continuation"]["body_start"], 11);
        assert!(reason.contains("第 10 行判断 (extra(n))"));
        let bad="若标志为 true，则跳过这条返回语句，继续执行第 9 行的 check(n) 和第 10 行起的工作分支。";
        assert!(scope_conflict(&m, input, &result, bad).is_some());
        assert!(scope_conflict(&m, input, &result, "第 5 行执行后必然执行第 11 行。").is_some());
        for ok in [
            reason.as_str(),
            "跳过返回后，继续判断第 10 行。",
            "跳过返回后，若 extra(n) 为真，进入第 10 行的工作分支。",
            "跳过返回后，进入第 12 行的工作分支。",
            "跳过返回后，进入第 10 行的工作分支吗？",
        ] {
            assert!(scope_conflict(&m, input, &result, ok).is_none(), "{ok}");
        }
        let draft = format!("先看分支。{bad}再看结果。");
        assert!(sentence::Edit::example_scope(&m, input, &result, &draft).is_some());
        let fields = json!({"example_input": input,"example_result":result});
        let feedback=format!("VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「原文」「依据」建议改为“{bad}”");
        assert!(article_findings::evidence::repair_conflict(&m, &fields, &feedback).is_some());
    }

    #[test]
    fn unrelated_followups_and_legacy_receipts_cannot_supply_a_new_proof() {
        for other in [
            RAW.replace("check(n);", "return n;"),
            RAW.replace("  }\n }", "  } n++;\n }"),
        ] {
            assert!(after(&material(&other), 5).is_none());
        }
        let legacy: Join = serde_json::from_value(json!("原有批注")).unwrap();
        assert_eq!(legacy.note(), "原有批注");
        assert_eq!(json!(legacy), "原有批注");
    }
}
