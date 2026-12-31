// Generate one-factor contrasts from the same evaluator used for the guard
// chart. The model sees the example, the retelling and the questions.
use super::*;
mod diagnosis;

pub(in crate::code2book) struct Challenge {
    pub(in crate::code2book) focus: String,
    pub(in crate::code2book) quote: Option<String>,
    operator: &'static str,
    cases: Vec<(String, Option<bool>, bool)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    evaluated: String,
    condition: String,
    rhs: String,
    action: String,
    reason: String,
}

impl Chart<'_> {
    pub(in crate::code2book) fn challenge(&self, retell: &str, facts: &[Value]) -> Challenge {
        let contradiction = retell.split_inclusive(['。', '！', '？']).find(|s| {
            !s.ends_with('？')
                && !s.contains(['“', '「'])
                && [
                    "这个判断没成立就提前返回",
                    "第一处条件为假就提前返回",
                    "第一个条件不成立就直接返回",
                ]
                .iter()
                .any(|phrase| s.contains(phrase))
        });
        let first = contradiction.is_some() || facts.iter().any(|f| f["status"] != "match");
        let line = if first {
            self.first_exit
        } else {
            self.second_exit
        } - 1;
        let quote = contradiction
            .or_else(|| {
                retell.split_inclusive(['。', '！', '？']).find(|s| {
                    if first {
                        s.contains(&self.left) || s.contains(&self.negated) || s.contains("短路")
                    } else {
                        s.contains("判空")
                            || s.contains("空指针")
                            || s.contains("NULL")
                            || s.contains(&format!("第{line}行"))
                    }
                })
            })
            .map(str::to_owned);
        if first {
            let cases = [(false, false), (true, false), (true, true)]
                .into_iter()
                .map(|(a, b)| {
                    let c = self.evaluate(a, b, Equal, false);
                    let q = format!(
                        "第 {line} 行，{} 返回 {a}，{} 若被调用会返回 {b}。",
                        self.left, self.negated
                    );
                    // The question asks for the RHS of && after negation.
                    (q, c.right.map(|v| !v), c.exit == Some(self.first_exit))
                })
                .collect();
            Challenge {
                operator:"&&",
                focus: format!(
                    "第 {line} 行右侧 !{} 是否求值，取反后结果是什么？接下来会执行第 {} 行的 return 吗？",
                    self.negated,self.first_exit
                ),
                quote,
                cases,
            }
        } else {
            let cases = [(Greater, true), (Equal, true), (Equal, false)]
                .into_iter()
                .map(|(size, null)| {
                    let c = self.evaluate(false, false, size, null);
                    let q = format!(
                        "已到达第 {line} 行，{} {} {}，{} {}。",
                        self.value,
                        if size == Greater { "大于" } else { "等于" },
                        self.limit,
                        self.pointer,
                        if null { "为空" } else { "非空" }
                    );
                    (q, c.null_test, c.exit == Some(self.second_exit))
                })
                .collect();
            Challenge {
                operator:"||",
                focus: format!(
                    "第 {line} 行是否执行 {} == NULL，比较结果是什么？接下来会执行第 {} 行的 return 吗？",
                    self.pointer,self.second_exit
                ),
                quote,
                cases,
            }
        }
    }
}

impl Challenge {
    pub(in crate::code2book) fn questions(&self) -> Value {
        json!({"focus":self.focus,"questions":self.cases.iter().map(|c|&c.0).collect::<Vec<_>>()})
    }

    pub(in crate::code2book) fn grade(&self, raw: &str) -> Result<Value, String> {
        let replies: Vec<Reply> = decode(raw)?;
        if replies.len() != self.cases.len() {
            return Err("每个情形都需要一条作答，按原顺序排列".into());
        }
        let mut rows = Vec::new();
        for ((question, rhs, returns), reply) in self.cases.iter().zip(replies) {
            if !matches!(reply.evaluated.as_str(), "执行" | "跳过" | "无法确定")
                || !matches!(reply.condition.as_str(), "真" | "假" | "无法确定")
                || !matches!(reply.rhs.as_str(), "跳过" | "真" | "假" | "无法确定")
                || !matches!(reply.action.as_str(), "返回" | "继续" | "无法确定")
                || !(2..=160).contains(&reply.reason.trim().chars().count())
            {
                return Err("请核对 evaluated、rhs、condition、action 的用词和 reason 长度".into());
            }
            let right = match rhs {
                None => "跳过",
                Some(true) => "真",
                Some(false) => "假",
            };
            let action = if *returns { "返回" } else { "继续" };
            let opposite = if self.operator == "&&" { "||" } else { "&&" };
            let warning = reply.reason.contains(opposite).then(|| {
                format!(
                    "本题源码使用 {}，解释提到了 {opposite}，请核对是否混用了两处判断。",
                    self.operator
                )
            });
            let diagnosis = reply.diagnose(self.operator, right, action, warning.is_some());
            let status = if (reply.rhs != "无法确定" && reply.rhs != right)
                || (reply.action != "无法确定" && reply.action != action)
            {
                "conflict"
            } else if diagnosis["kind"] != "match" {
                "unknown"
            } else {
                "match"
            };
            rows.push(
                json!({"question":question,"actual":format!("{} / {}",reply.rhs,reply.action),
                "expected":format!("{right} / {action}"),"status":status,"reason":reply.reason,"warning":warning,"diagnosis":diagnosis}),
            );
        }
        Ok(json!(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::material;
    use super::*;
    #[test]
    fn null_pointer_does_not_imply_a_null_test() {
        let m = material();
        let c = chart(&m).unwrap();
        let pair = c.challenge("取到了指针。空指针时要判空。", &[]);
        assert_eq!(pair.quote.as_deref(), Some("空指针时要判空。"));
        assert!(!pair.questions().to_string().contains("expected"));
        let replies = r#"[{"evaluated":"执行","condition":"真","rhs":"真","action":"返回","reason":"空指针"},{"evaluated":"执行","condition":"真","rhs":"真","action":"返回","reason":"等于上限"},{"evaluated":"执行","condition":"假","rhs":"假","action":"无法确定","reason":"尚不清楚"}]"#;
        let rows = pair.grade(replies).unwrap();
        assert_eq!(rows[0]["expected"], "跳过 / 返回");
        assert_eq!(rows[0]["status"], "conflict");
        assert_eq!(rows[1]["status"], "match");
        assert_eq!(rows[2]["status"], "unknown");
        assert_eq!(rows[2]["expected"], "假 / 继续");
        assert!(pair.grade("[]").is_err());
        let mixed = pair
            .grade(&replies.replace("等于上限", "&& 左侧为假"))
            .unwrap();
        assert_eq!(mixed[1]["status"], "unknown");
        assert!(mixed[1]["warning"]
            .as_str()
            .unwrap()
            .contains("源码使用 ||"));
    }
    #[test]
    fn contradictory_prose_requires_a_first_guard_retry() {
        let m = material();
        let c = chart(&m).unwrap();
        let p = c.challenge("左侧为真。只要这个判断没成立就提前返回。", &[]);
        assert!(p.focus.contains("第 44 行的 return"));
        assert_eq!(p.quote.as_deref(), Some("只要这个判断没成立就提前返回。"));
        assert!(c
            .challenge("这个判断没成立就提前返回？", &[])
            .focus
            .contains("第 48 行的 return"));
    }

    #[test]
    fn failed_first_guard_takes_priority_and_grades_negated_rhs() {
        let m = material();
        let c = chart(&m).unwrap();
        let p = c.challenge("未提到判断", &[json!({"status":"unknown"})]);
        assert!(p.quote.is_none());
        assert!(p.focus.contains("!initialized()"));
        assert_eq!(
            p.cases.iter().map(|r| (r.1, r.2)).collect::<Vec<_>>(),
            [(None, false), (Some(true), true), (Some(false), false)]
        );
    }
}
