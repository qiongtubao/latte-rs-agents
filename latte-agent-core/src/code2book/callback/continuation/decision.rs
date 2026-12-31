//! Two adjacent callback guards, separated by exactly one pointer lookup.
//! Decline to join isolated return facts across any other instructions.
use super::*;
mod notes;
mod cases;

#[derive(Serialize)]
pub(in crate::code2book) struct Chart<'a> {
    first_exit: usize,
    left: String,
    pub(in crate::code2book) negated: String,
    lookup_line: usize,
    lookup: &'a str,
    second_exit: usize,
    value: &'a str,
    limit: &'a str,
    pointer: &'a str,
    call: String,
}

pub(in crate::code2book) fn chart(m: &Material) -> Option<Chart<'_>> {
    let b = bound(m)?;
    let proof = guard::proofs(m).into_iter().find(|p| p.exit < b.guard)?;
    let raw = &m.code[proof.guard - m.start_line..=proof.exit + 1 - m.start_line].join("\n");
    let tree = return_facts::parse_c(raw)?;
    let test = tree
        .root_node()
        .named_child(0)?
        .child_by_field_name("condition")?;
    let (left, negated) = guard::conjunction(raw, test.named_child(0)?)?;
    let mut gap = (proof.exit + 2..b.guard).filter(|n| !m.code[n - m.start_line].trim().is_empty());
    let lookup_line = gap.next()?;
    if gap.next().is_some() {
        return None;
    }
    static LOOKUP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"^\s*[A-Za-z_]\w*\s*\*\s*([A-Za-z_]\w*)\s*=\s*([A-Za-z_]\w*\((?:false|true)?\));\s*$",
        )
        .unwrap()
    });
    let c = LOOKUP.captures(&m.code[lookup_line - m.start_line])?;
    if c.get(1)?.as_str() != b.pointer {
        return None;
    }
    let lookup = c.get(2)?.as_str();
    let call = proof
        .statement
        .strip_prefix("return ")?
        .strip_suffix(';')?
        .trim();
    let (name, arg) = call.split_once('(')?;
    if !identifier(name)
        || arg.strip_suffix(')')? != b.value
        || [name, b.value, b.limit, b.pointer, lookup, &left, &negated]
            .iter()
            .any(|s| !s.is_ascii() || s.len() > 24)
    {
        return None;
    }
    Some(Chart {
        first_exit: proof.exit,
        left,
        negated,
        lookup_line,
        lookup,
        second_exit: b.guard + 1,
        value: b.value,
        limit: b.limit,
        pointer: b.pointer,
        call: call.into(),
    })
}

// A bool literal at the call site alone doesn't define the callee's policy.
// Limit replacement to one complete lookup clause, preserving surrounding prose.
pub(in crate::code2book) fn lookup_correction(
    m: &Material,
    note_line: Option<usize>,
    text: &str,
) -> Option<String> {
    if !text.contains("表示")
        || !text.contains("调用")
        || text.contains(['“', '”', '「', '」', '`', '？', '?'])
    {
        return None;
    }
    let chart = chart(m)?;
    let line = chart.lookup_line;
    let pointer = chart.pointer;
    let lookup = chart.lookup;
    let (callee, arg) = lookup.strip_suffix(')')?.split_once('(')?;
    if arg.is_empty()
        || note_line.is_some_and(|n| n != line)
        || m.supporting_evidence
            .iter()
            .any(|e| e.source.symbol == callee)
        || article_contract::locations::overlaps_other_file(m, line)
    {
        return None;
    }
    let ty = m.code[line - m.start_line].split_once('*')?.0.trim();
    let prefix = if note_line.is_some() {
        format!("调用 {lookup} ")
    } else {
        format!("第 {line} 行调用 {lookup} ")
    };
    let (before, tail) = text.split_once(&prefix)?;
    if tail.contains(&prefix) || (note_line.is_some() && !before.is_empty()) {
        return None;
    }
    let end = tail.find(['。', '；']).unwrap_or(tail.len());
    let clause = &tail[..end];
    let (action, policy) = clause.split_once('，')?;
    if !action.starts_with(['取', '获'])
        || !action.ends_with(pointer)
        || !["参数", "传入"].iter().any(|p| {
            let Some(rest) = policy.strip_prefix(&format!("{p} {arg} 表示")) else {
                return false;
            };
            rest.trim_start_matches("此处") == "不触发分配"
                || rest.trim_start_matches("此处") == format!("不触发分配，结果存入 {pointer}")
        })
    {
        return None;
    }
    Some(format!("{before}{prefix}并将返回值存入局部指针 {pointer}（类型为 {ty} *）。接下来的判断可能用到这个指针{}", &tail[end..]))
}

impl Chart<'_> {
    // Only a complete, affirmative restatement of the verified OR guard.
    // A longer claim may include a real error and needs its own review.
    pub(in crate::code2book) fn verified_null_check(&self, quote: &str) -> bool {
        let compact: String = quote.chars().filter(|c| !c.is_whitespace()).collect();
        let clause = compact.trim_end_matches('。');
        let clause = clause.strip_prefix("并且").unwrap_or(clause);
        ["不超过", "未超过"].iter().any(|op| {
            clause == format!("第{}行只有在{}{op}{}时才会比较{}与NULL",
                self.second_exit - 1, self.value, self.limit, self.pointer)
        })
    }

    pub(in crate::code2book) fn continuation(&self) -> String {
        let Self {
            first_exit,
            left,
            negated,
            lookup_line,
            lookup,
            second_exit,
            value,
            limit,
            pointer,
            call,
        } = self;
        format!("反过来，若 {left} 为假，&& 会跳过 {negated}。若两者都为真，取反后右边为假。这两种情况都不会在第 {first_exit} 行返回。第 {lookup_line} 行先调用 {lookup}，把结果存入局部变量 {pointer}。第 {} 行的两个条件用 || 连接，只需一个成立。{value} 大于 {limit} 时直接走到第 {second_exit} 行。若 {value} 不超过 {limit}（包括刚好相等），就要检查 {pointer}。此时若 {pointer} 为 NULL，第 {second_exit} 行同样返回 {call} 的结果。只有 {value} 不超过 {limit} 且 {pointer} 不为 NULL 才会继续往下执行，这还不能保证最终成功。",second_exit-1)
    }

    pub(in crate::code2book) fn prose_error(&self, text: &str) -> Option<String> {
        if text.contains("形参") {
            let declared = format!("形参{}", self.pointer);
            for s in text.split_inclusive(['。', '！', '？', '?', '；']) {
                let compact: String = s
                    .chars()
                    .filter(|c| !c.is_whitespace() && *c != '`')
                    .collect();
                if !s.ends_with(['？', '?'])
                    && !["不", "并非", "误", "“", "「"]
                        .iter()
                        .any(|w| s.contains(w))
                    && ["存入", "赋给", "保存到", "写入"].iter().any(|verb| {
                        compact
                            .split_once(&format!("{verb}{declared}"))
                            .is_some_and(|(_, tail)| {
                                !tail.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                            })
                    })
                {
                    return Some(format!(
                        "第 {} 行声明的 {} 是局部变量，请区分局部变量和函数形参。",
                        self.lookup_line, self.pointer
                    ));
                }
            }
        }
        self.false_implies_skip(text).or_else(|| self.null_evaluation_error(text)).or_else(|| self.short_circuit_error(text))
    }

    // For (value > limit || pointer == NULL), the left side alone decides
    // whether the comparison runs. Its result cannot be its prerequisite.
    fn null_evaluation_error(&self, text: &str) -> Option<String> {
        if !text.contains("只有") { return None; }
        static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(
                r"^只有(?:在)?([A-Za-z_]\w*?)(?:为|是|==)(?:NULL|空)(?:时)?[，,]?才(?:会|需要|要)?(?:真正)?(?:判空|比较一次|进行判空|检查是否为空|执行判空)$"
            ).unwrap()
        });
        let compact: String = text.chars().filter(|c| !c.is_whitespace() && *c != '`').collect();
        for clause in compact.split_inclusive(['。', '！', '；', ';', '？', '?']) {
            if clause.ends_with(['？', '?']) { continue; }
            let claim = clause.trim_end_matches(['。', '！', '；', ';']);
            if CLAIM.captures(claim).is_some_and(|c| &c[1] == self.pointer) {
                return Some(format!(
                    "第 {} 行是否判空取决于 {} 是否超过 {}。恰好等于上限时，即使 {} 非空也会执行比较，结果为假。请区分是否比较和比较结果。",
                    self.second_exit - 1, self.value, self.limit, self.pointer
                ));
            }
        }
        None
    }

    // Limit this check to affirmative claims about the first guard.
    // The following disjunction CAN short-circuit to true.
    fn short_circuit_error(&self, text: &str) -> Option<String> {
        let line = self.first_exit - 1;
        let compact: String = text
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '`')
            .collect();
        for s in compact.split_inclusive(['。', '！', '？', '?', '；']) {
            if !s.starts_with(&format!("第{line}行"))
                || s.ends_with(['？', '?'])
                || s.contains("||")
                || s.contains(&format!("第{}行", self.second_exit - 1))
                || ["不", "没有", "并非", "错误", "误以为", "“", "「"]
                    .iter()
                    .any(|w| s.contains(w))
            {
                continue;
            }
            if ["短路取到条件为真", "短路为真", "短路得到真", "短路求值为真"]
                .iter()
                .any(|w| s.contains(w))
            {
                return Some(format!("第 {line} 行的 && 只有左边为假才短路，此时整个条件为假。若条件成立，两边都已求值。"));
            }
        }
        None
    }

    pub(in crate::code2book) fn example(&self) -> (String, String, String) {
        let Self {
            first_exit,
            left,
            negated,
            lookup_line,
            lookup,
            second_exit,
            value,
            limit,
            pointer,
            call,
        } = self;
        (
            format!("假设 {left} 返回假，{value} 大于 {limit}，而 {lookup} 返回 NULL。程序会检查 {pointer} 是否为空吗？"),
            format!("不会。第 {lookup_line} 行已经取到了 {pointer}，但程序没有检查它是否为空，就在第 {second_exit} 行返回了 {call} 的结果。"),
            format!("第 {} 行的左边为假，跳过 {negated}，所以没有在第 {first_exit} 行返回。接着执行 {lookup}。到了第 {} 行，光凭 {value} 超限就知道整个条件成立，右边的判空可以跳过。换一个条件试试。若把 {value} 降到上限，程序就会查出 {pointer} 为空，仍在第 {second_exit} 行返回。再对照第一处返回，若 {left} 为真且 {negated} 为假，第 {first_exit} 行就已返回，连 {lookup} 都不会调用。",first_exit-1,second_exit-1)
        )
    }

    pub(in crate::code2book) fn framing(&self) -> (String, String) {
        (format!("第 {} 行已经调用 {} 取到了 {}，为什么还可能跳过判空，直接返回？",
            self.lookup_line, self.lookup, self.pointer),
         format!("{} 大于 {} 时，|| 左边已经为真，右边的判空被跳过。条件成立，程序随即在第 {} 行提前返回 {} 的结果。",
            self.value, self.limit, self.second_exit, self.call))
    }

    pub(in crate::code2book) fn exercise(&self) -> (String, String) {
        // The example already answers the equality + NULL case. Change
        // just the pointer and ask about both evaluation and control flow.
        (format!("已执行到第 {} 行，若 {} 恰好等于 {}，但 {} 非空，程序会怎样判断，接下来走哪条路？",
            self.second_exit - 1, self.value, self.limit, self.pointer),
         format!("相等不算超过上限，所以仍要比较 {} 与 NULL。指针非空，比较结果为假。程序跳过第 {} 行的返回语句，继续往下执行。此时还不能断定最终结果。",
            self.pointer, self.second_exit))
    }

    pub(in crate::code2book) fn previous_exercise(&self) -> (String, String) {
        (format!("已执行到第 {} 行，若 {} 恰好等于 {}，且 {} 为 NULL，会在哪里返回？",self.second_exit-1,self.value,self.limit,self.pointer),
        format!("第 {} 行返回 {}。相等不算超过上限，所以还要判空。此时 {} 为 NULL，第二个条件成立。",self.second_exit,self.call,self.pointer))
    }

    pub(in crate::code2book) fn render(&self, md: &mut String, html: &mut String) {
        let Self {
            first_exit: a,
            left,
            negated,
            lookup_line,
            lookup,
            second_exit: b,
            value,
            limit,
            pointer,
            call,
        } = self;
        let title = "两处返回，究竟走哪一处？";
        let intro=format!("第 {} 行先看 {left}。它为假时跳过 {negated}，直接往下走。只有前者为真、后者为假，才会在第 {a} 行返回。",a-1);
        let caption=format!("第 {lookup_line} 行先调用 {lookup}。第 {} 行即使发现 {value} 超过 {limit}，省去的也只是检查 {pointer} 是否为空。两处返回交回的都是 {call} 的结果。",b-1);
        let labels = [
            format!("第 {} 行条件成立？", a - 1),
            format!("第 {lookup_line} 行调用 {lookup}"),
            format!("{value} 超过上限？"),
            format!("{pointer} 为空？"),
            "继续执行，结果待定".into(),
        ];
        let _ = writeln!(md, "\n### {title}\n\n{intro}\n\n```mermaid\nflowchart TD");
        let _ = write!(
            html,
            r##"<h3>{title}</h3><p>{intro}</p><figure style="margin:1em 0;overflow:auto"><svg viewBox="0 0 540 330" style="width:100%;min-width:380px;font:15px system-ui;text-anchor:middle;fill:#183a57" role="img" aria-label="{title}"><title>{title}</title>"##
        );
        for (i, label) in labels.iter().enumerate() {
            let y = 24 + i * 70;
            let _ = write!(
                html,
                r##"<rect x="4" y="{}" width="310" height="42" rx="8" fill="#e1edfc"/><text x="159" y="{}">{label}</text>"##,
                y - 21,
                y + 5
            );
            if i == 4 {
                break;
            }
            let edge = if i == 1 { "" } else { "|\"否\"|" };
            let _ = writeln!(
                md,
                "    step{i}[\"{label}\"] -->{edge} step{}[\"{}\"]",
                i + 1,
                labels[i + 1]
            );
            let _ = write!(
                html,
                r##"<path d="M159 {}v21m-5 0h10l-5 6z" stroke="#45698b"/>"##,
                y + 21
            );
            if i == 1 {
                continue;
            }
            let n = if i == 0 { a } else { b };
            let _ = writeln!(md, "    step{i} -->|\"是\"| ret{n}[\"第 {n} 行返回\"]");
            let _ = write!(
                html,
                r##"<text x="181" y="{}">否</text><path d="M314 {y}h68m0 -5v10l6 -5z" stroke="#45698b"/><text x="350" y="{}">是</text><rect x="390" y="{}" width="146" height="42" rx="8" fill="#d9f4e9"/><text x="463" y="{}">第 {n} 行返回</text>"##,
                y + 40,
                y - 6,
                y - 21,
                y + 5
            );
        }
        let _ = writeln!(md, "```\n\n{caption}\n");
        let _ = write!(
            html,
            "</svg><figcaption>{caption}</figcaption></figure><table>"
        );
        let first = format!("第 {a} 行返回");
        let second = format!("第 {b} 行返回");
        for (i, row) in [
            [
                format!("第 {} 行条件", a - 1),
                format!("{value} 超限？"),
                format!("{pointer} 为空？"),
                "下一步".into(),
            ],
            ["成立".into(), "未执行".into(), "未执行".into(), first],
            ["不成立".into(), "是".into(), "跳过".into(), second.clone()],
            ["不成立".into(), "否".into(), "是".into(), second],
            ["不成立".into(), "否".into(), "否".into(), "继续执行".into()],
        ]
        .iter()
        .enumerate()
        {
            let _ = writeln!(md, "| {} |", row.join(" | "));
            if i == 0 {
                md.push_str("| --- | --- | --- | --- |\n");
            }
            let tag = if i == 0 { "th" } else { "td" };
            html.push_str("<tr>");
            for cell in row {
                let _ = write!(html, "<{tag}>{cell}</{tag}>");
            }
            html.push_str("</tr>");
        }
        html.push_str("</table>");
        md.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn material() -> Material {
        let mut m = guard::tests::material();
        m.code[4] = "if (unlikely((n > MAX) || ptr == NULL)) {".into();
        m.code.insert(4, "state_t *ptr = fetch(false);".into());
        m
    }

    #[test]
    fn evaluation_is_independent_of_the_null_comparison_result() {
        let mut m = material();
        let advice = "可补一句：“超限时跳过判空；只有 ptr 为 NULL 时才需要真正比较一次。”";
        let issue = guard::conflict(&m, advice).unwrap();
        assert!(issue.contains("第 47 行") && issue.contains("非空也会执行比较"));
        let check = |s: &str| article_findings::evidence::advice_conflict(
            &m, &json!({}), "example_reason", s
        );
        assert_eq!(check(advice), Some(issue));
        assert!(check("改为“只有 ptr 为空才会判空。”").is_some());
        for ok in [
            "只有 n 不超过 MAX 时才会判空。",
            "只有 ptr 为 NULL 时才返回。",
            "只有 ptr 为 NULL 时才会判空？",
            "只有 next 为 NULL 时才会判空。",
            "去掉“只有 ptr 为空才会判空。”",
            "改为“等于上限时仍会判空。”，原句只有 ptr 为空才会判空。",
        ] {
            assert!(check(ok).is_none(), "{ok}");
        }
        m.code[5] = "if (unlikely((n >= MAX) || ptr == NULL)) {".into();
        assert!(guard::conflict(&m, advice).is_none());
    }

    #[test]
    fn cached_advice_can_only_lose_authority_on_the_same_publication() {
        let m = material();
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let path = ".latte/code2book/book/advisories/ch/lesson.json";
        let reference = "book/ch/lesson";
        let row = |advice: &str| json!({
            "target":"example_reason",
            "suggestion":format!("example_reason：原文「条件」 {advice} @test"),
            "proposal":{"target":"example_reason","quote":"条件",
                "suggestion":advice,"evidence_ids":["@test"]}
        });
        let bad = row("只有 ptr 为 NULL 时才需要真正比较一次。");
        let good = row("只有 n 不超过 MAX 时才会判空。");
        let mut saved = json!({"article":reference, "base":"old", "entries":[bad, good]});
        atomic_write(cwd, &published_draft("book", "ch", "lesson"), "{}").unwrap();
        let run = || polish::refresh_advice(cwd, reference, &m).unwrap();
        atomic_write(cwd, path, &compact(&saved).unwrap()).unwrap();
        assert_eq!(run(), "");
        saved["base"] = json!(publication::sha256(b"{}"));
        atomic_write(cwd, path, &compact(&saved).unwrap()).unwrap();
        assert!(run().contains("1 条"));
        let after: Value = decode(&std::fs::read_to_string(cwd.join(path)).unwrap()).unwrap();
        assert!(after["entries"][0]["target"].is_null());
        assert!(after["entries"][0]["manual_reason"].is_string());
        assert_eq!(after["entries"][1], good);
        assert_eq!(run(), "");
    }

    #[test]
    fn recheck_only_verified_callback_quotes_before_repair() {
        let m = material();
        let pair = guard::opening(&m).unwrap();
        let question = &m.callback_ctx.as_ref().unwrap().incoming[0].question;
        let claim = "并且第 47 行只有在 n 不超过 MAX 时才会比较 ptr 与 NULL";
        let d = json!({"explanation":format!("{pair}{claim}。")});
        let check = |quote: &str| article_findings::evidence::repair_conflict(
            &m, &d, &format!("VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「{quote}」「依据」影响：条件错误。建议：改为其他条件")
        );
        assert!(check(question).is_some());
        assert!(check(claim).is_some());
        for other in [claim.replace("不超过", "超过"), claim.replace("47", "48"),
                      format!("{claim}，并立即返回")] {
            assert!(guard::review_conflict(&m, &other, &other).is_none());
        }
        assert!(guard::review_conflict(&m, question, question).is_none());
        assert!(guard::review_conflict(&m, &pair.repeat(2), question).is_none());
    }

    #[test]
    fn lookup_citations_use_the_declared_type_and_preserve_other_clauses() {
        let mut m = material();
        let note = "调用 fetch(false) 取得当前线程缓存指针并存入 ptr，参数 false 表示不触发分配。";
        let reason="先执行判断。第 46 行调用 fetch(false) 获取状态 ptr，传入 false 表示此处不触发分配，结果存入 ptr；再判断大小。";
        let repaired = lookup_correction(&m, None, reason).unwrap();
        assert!(repaired.starts_with("先执行判断。第 46 行调用 fetch(false)"));
        assert!(repaired.ends_with("；再判断大小。"));
        assert!(!repaired.contains("不触发分配"));
        assert!(lookup_correction(&m, None, &repaired).is_none());
        let fixed = lookup_correction(&m, Some(46), note).unwrap();
        assert!(fixed.contains("局部指针 ptr（类型为 state_t *）"));
        assert!(lookup_correction(&m, Some(47), note).is_none());
        assert!(lookup_correction(&m, None, &reason.repeat(2)).is_none());
        assert!(lookup_correction(&m, None, &reason.replace("false 表示", "true 表示")).is_none());
        assert!(lookup_correction(&m, Some(46), &format!("「{note}」")).is_none());
        m.supporting_evidence.push(SupportingEvidence {
            source: Source {
                path: "state.c".into(),
                symbol: "fetch".into(),
                start: 1,
                end: 3,
                definition: None,
            },
            code: vec![],
        });
        assert!(lookup_correction(&m, Some(46), note).is_none());
        assert!(lookup_correction(&m, None, reason).is_none());
    }

    #[test]
    fn table_and_exercise_follow_pinned_sites() {
        let m = material();
        let c = chart(&m).unwrap();
        let opening = guard::opening(&m).unwrap();
        assert!(opening.contains("包括刚好相等"));
        assert!(opening.contains("若 ptr 为 NULL，第 48 行同样返回 slow(n) 的结果"));
        let (_, result, reason) = c.example();
        assert!(result.contains("第 48 行返回了 slow(n) 的结果"));
        assert!(reason.contains("跳过 initialized()"));
        let (mut md, mut html) = Default::default();
        c.render(&mut md, &mut html);
        assert!(md.contains("| 不成立 | 是 | 跳过 | 第 48 行返回 |"));
        assert!(md.contains("第 46 行先调用 fetch(false)"));
        assert!(html.contains("第 44 行返回"));
        assert_eq!(html.matches("<tr>").count(), 5);
        let (opening, recap) = c.framing();
        assert!(opening.contains("第 46 行") && opening.contains("fetch(false)"));
        assert!(recap.contains("判空被跳过") && recap.contains("第 48 行提前返回 slow(n)"));
        let (q, a) = c.exercise();
        assert_eq!(q.matches('？').count(), 1);
        assert!(q.contains("n 恰好等于 MAX"));
        assert!(q.contains("ptr 非空"));
        assert!(a.contains("跳过第 48 行") && a.contains("比较结果为假"));
        assert!(c.previous_exercise().1.contains("第 48 行返回 slow(n)"));
    }

    #[test]
    fn existing_guard_exercises_stay_bound_to_their_own_answer() {
        let mut m = material();
        m.coverage = Some(decode(&json!({"stages":["branch"], "condition":"假设已到达判断", "observe":"是否返回"}).to_string()).unwrap());
        let c = chart(&m).unwrap();
        let (input, result, reason) = c.example();
        let old = c.previous_exercise();
        let get = |question| article_batches::exercise_for(&m, &input, &result, Some(&reason), question);
        assert_eq!(get(None), Some(c.exercise()));
        assert_eq!(get(Some(&old.0)), Some(old.clone()));
        assert!(article_batches::exercise_for(&m, &input, &result, Some("另一个推演"), Some(&old.0)).is_none());
    }

    #[test]
    fn lookup_is_a_local_not_a_parameter() {
        let m = material();
        assert!(guard::conflict(&m, "指针存入形参 ptr。").is_some());
        assert!(guard::conflict(&m, "指针存入形参 ptr_next。").is_none());
        assert!(guard::conflict(&m, "指针存入局部变量 ptr。").is_none());
    }

    #[test]
    fn short_circuit_truth_depends_on_the_operator() {
        let m = material();
        assert!(guard::conflict(
            &m,
            "第 43 行在 ready() 为真且 initialized() 为假时短路取到条件为真。"
        )
        .is_some());
        for s in [
            "第 47 行短路为真。",
            "第 43 行短路为真吗？",
            "第 43 行不会短路为真。",
            "第 43 行左边为假时短路。",
        ] {
            assert!(guard::conflict(&m, s).is_none());
        }
    }

    #[test]
    fn cannot_join_unrelated_tests_or_skip_intervening_work() {
        for (i, s) in [
            (1, "if (ready() || unlikely(!initialized())) {"),
            (4, "state_t *other = fetch(false);"),
            (5, "if (unlikely((other > MAX) || ptr == NULL)) {"),
            (5, "if (unlikely((n >= MAX) || ptr == NULL)) {"),
            (6, "return other(n);"),
        ] {
            let mut m = material();
            m.code[i] = s.into();
            assert!(chart(&m).is_none(), "{s}");
        }
        let mut m = material();
        m.code.insert(5, "mutate(ptr);".into());
        assert!(chart(&m).is_none());
    }
}
