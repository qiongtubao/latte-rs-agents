//! The value assigned from a call can correlate with the guarded flag.
//! Only the operand in the actual comparison selects the early return.
use super::*;

#[derive(Serialize)]
pub(super) struct Basis<'a> {
    guard_line: usize,
    expression: String,
    tested_variable: &'a str,
    assigned_result: &'a str,
    pub(super) address_argument: usize,
    return_line: usize,
}

impl Decision {
    pub(super) fn basis(&self) -> Option<Basis<'_>> {
        let binding = self.assignment.as_ref()?;
        Some(Basis {
            guard_line: self.guard_line,
            expression: self.predicate.expression(&self.flag)?,
            tested_variable: &self.flag,
            assigned_result: &binding.result,
            address_argument: binding.position,
            return_line: self.return_line,
        })
    }
}

impl Basis<'_> {
    pub(super) fn conclusion(&self) -> String {
        format!(
            "返回值赋给 {}。第 {} 行用 {} 决定是否执行第 {} 行的返回语句。",
            self.assigned_result, self.guard_line, self.expression, self.return_line
        )
    }

    // Reject only direct attributions to this guard or an exclusive claim
    // about the result at this call site. A later assertion is independent.
    pub(super) fn conflict(&self, d: &Decision, text: &str) -> Option<String> {
        if !text.contains(self.assigned_result) {
            return None;
        }
        static GUARD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"(?:^|[，,：:])第([0-9]+)行(?:的条件是|判断|检查|依据|根据)(?:返回值)?",
                r"([a-zA-Z_][a-zA-Z_0-9]*)(?:是否为空|是否非空|==NULL|!=NULL|决定是否提前返回)?(?:$|[，,：:])"
            )).unwrap()
        });
        static EXCLUSIVE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"(?:^|[，,：:])第([0-9]+)(?:至([0-9]+))?行(?:拿到|得到|接收)的(?:非空)?",
                r"([a-zA-Z_][a-zA-Z_0-9]*)才是[^，,：:]{0,24}(?:直接凭据|唯一依据|判断依据|分支条件)$"
            )).unwrap()
        });
        for sentence in text.split(['。', '；', ';', '\n']) {
            if sentence.contains(['？', '?', '“', '”', '「', '」', '"']) {
                continue;
            }
            let plain = sentence.replace([' ', '\t', '`'], "");
            let swapped = GUARD
                .captures_iter(&plain)
                .any(|c| c[1].parse() == Ok(self.guard_line) && &c[2] == self.assigned_result);
            let exclusive = EXCLUSIVE.captures_iter(&plain).any(|c| {
                c[1].parse() == Ok(d.call_line)
                    && &c[3] == self.assigned_result
                    && c.get(2).is_none_or(|v| {
                        v.as_str().parse::<usize>().ok() == d.assignment.as_ref().map(|b| b.end)
                    })
            });
            if swapped || exclusive {
                return Some(format!(
                    "{} 请把返回值的含义与分支实际读取的 {} 分开说明。",
                    self.conclusion(),
                    self.tested_variable
                ));
            }
        }
        None
    }
}
