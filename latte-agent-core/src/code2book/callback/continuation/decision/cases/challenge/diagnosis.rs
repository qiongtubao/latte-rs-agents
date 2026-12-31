// Diagnose the first observable divergence. Neither a disagreement with the
// source nor a self-contradiction proves that the article needs an edit.
use super::*;

const UNKNOWN: &str = "无法确定";

fn skip_claim(reason: &str, operator: &str) -> Option<&'static str> {
    for clause in reason.split_inclusive(['。', '，', '；', '？', '?', '！', ',', ';']) {
        if clause.ends_with(['？', '?'])
            || [
                "并非",
                "不是",
                "不能",
                "不应",
                "没有跳过",
                "未跳过",
                "不跳过",
                "如果",
                "假如",
                "误以为",
                "“",
                "「",
            ]
            .iter()
            .any(|w| clause.contains(w))
        {
            continue;
        }
        let text = clause.replace([' ', '`'], "");
        if text.contains("跳过右侧")
            || text.contains("右侧被跳过")
            || text.contains("右侧不求值")
            || (operator == "||" && (text.contains("跳过判空") || text.contains("不执行判空")))
        {
            return Some("跳过");
        }
        if text.starts_with("执行判空") && operator == "||" || text.starts_with("右侧被求值")
        {
            return Some("执行");
        }
    }
    None
}

impl Reply {
    pub(super) fn diagnose(
        &self,
        op: &str,
        right: &str,
        action: &str,
        operator_warning: bool,
    ) -> Value {
        let ran = if right == "跳过" {
            "跳过"
        } else {
            "执行"
        };
        let condition = if action == "返回" { "真" } else { "假" };
        let steps = [
            ("右侧求值", self.evaluated.as_str(), ran),
            ("右侧结果", self.rhs.as_str(), right),
            ("整个条件", self.condition.as_str(), condition),
            ("指定返回行", self.action.as_str(), action),
        ];
        let evidence:Vec<_>=steps.iter().map(|(label,actual,expected)|json!({"label":label,"actual":actual,"expected":expected})).collect();
        let report = |kind: &str, title: &str, detail: &str| json!({"kind":kind,"title":title,"detail":detail,"steps":evidence});
        let known = |s: &str| s != UNKNOWN;
        if known(&self.evaluated)
            && known(&self.rhs)
            && (self.evaluated == "跳过") != (self.rhs == "跳过")
        {
            return report(
                "fields",
                "求值字段矛盾",
                "跳过右侧时，右侧没有真假值。先核对是否把整个条件的值填入了右侧结果。",
            );
        }
        if known(&self.condition)
            && known(&self.action)
            && (self.condition == "真") != (self.action == "返回")
        {
            return report(
                "fields",
                "条件与去向矛盾",
                "这里条件成立就执行指定的 return。请核对是否把判断行和返回行混在了一起。",
            );
        }
        if let Some(claim) = skip_claim(&self.reason, op) {
            if (known(&self.evaluated) && self.evaluated != claim)
                || (known(&self.rhs) && (self.rhs == "跳过") != (claim == "跳过"))
            {
                return report(
                    "explanation",
                    "解释与字段矛盾",
                    &format!(
                        "解释提到「{claim}」，与右侧求值字段不一致。保留原答案，请先复核作答。"
                    ),
                );
            }
        }
        if operator_warning {
            return report("operator", "运算符待核对", "检查解释是否在讨论另一处判断。");
        }
        for (label, actual, expected) in steps {
            if actual == UNKNOWN {
                return report(
                    "unknown",
                    "信息不足",
                    &format!("无法确定「{label}」，请核对题目和示例给出的条件。"),
                );
            }
            if actual != expected {
                return report(
                    "trace",
                    &format!("首先核对{label}"),
                    &format!(
                        "作答为「{actual}」，源码推导为「{expected}」。请对照条件重走这一步。"
                    ),
                );
            }
        }
        report("match", "四项一致", "")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replay_skipped_null_check_with_true_field() {
        let mut r = Reply {
            evaluated: "执行".into(),
            rhs: "真".into(),
            condition: "真".into(),
            action: "返回".into(),
            reason: "size 大于上限，左边为真，短路跳过判空，整个 || 为真，执行第266行 return。"
                .into(),
        };
        let check = |r: &Reply| r.diagnose("||", "跳过", "返回", false)["kind"].clone();
        assert_eq!(check(&r), "explanation");
        r.evaluated = "跳过".into();
        assert_eq!(check(&r), "fields");
        r.rhs = "跳过".into();
        assert_eq!(check(&r), "match");
        r.action = "继续".into();
        assert_eq!(check(&r), "fields");
        r.condition = "假".into();
        assert_eq!(check(&r), "trace");
        r.condition = UNKNOWN.into();
        assert_eq!(check(&r), "unknown");
    }
    #[test]
    fn avoid_inferring_a_claim_from_questions_or_negation() {
        for raw in [
            "未跳过判空。",
            "没有跳过右侧。",
            "跳过判空吗？",
            "不应跳过右侧。",
            "跳过第 266 行。",
        ] {
            assert_eq!(skip_claim(raw, "||"), None);
        }
        assert_eq!(skip_claim("跳过判空。", "&&"), None);
    }
}
