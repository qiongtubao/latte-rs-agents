//! Deterministic, read-only routing. Never pass the rationale or other checks
//! to the reader. A missing signal is not a verdict.
use super::*;
use regex::Regex;
use std::sync::LazyLock;

#[derive(Debug, Serialize)]
pub struct ReadingCheck {
    role: &'static str,
    pub focus: &'static str,
    reason: &'static str,
}

pub(super) fn perspective(focus: &str) -> (&'static str, &'static str) {
    match focus {
        "facts" => ("book_technical", "技术审稿人"),
        "bridge" => ("book_editor", "责任编辑"),
        _ => ("book_reader", "初学者"),
    }
}

fn checks(title: &str, question: &str, goal: &str) -> Vec<ReadingCheck> {
    static TERM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"[a-zA-Z][a-zA-Z0-9]*[-_][a-zA-Z0-9]+|低水位|高水位|位掩码|指针低位|空标记|[A-Z]{3,}",
        )
        .unwrap()
    });
    static ASK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("什么|哪些|哪一|哪个|多少|如何|怎样|谁|为何|为什么|怎么|是否|能否|会不会")
            .unwrap()
    });
    static LIST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?:收到|拿到|接收|传入)([^，,。？；;]{3,48}?)(?:之?后|时)[，,]").unwrap()
    });
    let mut out = vec![];
    let mut add = |focus, reason| {
        out.push(ReadingCheck {
            focus,
            reason,
            role: perspective(focus).0,
        })
    };
    let has = |s: &str, words: &[&str]| words.iter().any(|w| s.contains(w));
    if has(
        question,
        &[
            "感到",
            "觉得",
            "害怕",
            "担心",
            "后悔",
            "困惑",
            "被要求",
            "它们各自",
        ],
    ) {
        add(
            "actor",
            "问题含心理动作、被动要求或复数指代，核对谁在执行动作",
        );
    }
    if TERM.is_match(title) {
        add("terms", "标题含内部标识、缩写或底层状态名");
    }
    let multiple = |s: &str| {
        s.split(['，', ',', '；', ';', '？', '?'])
            .filter(|part| ASK.is_match(part))
            .take(2)
            .count()
            == 2
    };
    // A single comparison or return contract often has several clauses.
    // These exceptions apply only to extra signals from the learning goal.
    let paired = (has(goal, &["成功", "拿到", "取到", "命中"])
        && has(goal, &["失败", "取不到", "没拿到", "未命中"]))
        || (goal.matches("什么状态").count() == 2 && goal.contains("不会"));
    let joint_return = goal.contains("返回值")
        && has(goal, &["错误码", "结果指针", "输出参数"])
        && !has(goal, &["随后", "接着", "之后", "然后"]);
    if (multiple(question) && !has(question, &["还是", "或者"]))
        || (multiple(goal) && !paired && !joint_return)
    {
        add("scope", "问题或目标有多个追问，核对能否独立作答");
    }
    if has(title, &["为什么", "为何", "之所以", "一定会", "必然"])
        && has(question, &["是否", "会不会", "能否", "吗", "是不是"])
    {
        add("spoiler", "标题给出原因或断言，正文仍在问是否发生");
    }
    let args = |s: &str| {
        LIST.captures(s)
            .map(|c| {
                c[1].split(['、', '与', '和'])
                    .map(str::trim)
                    .filter(|x| x.chars().count() >= 2)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let (a, b) = (args(question), args(goal));
    let mismatch = question.contains("参数")
        && goal.contains("参数")
        && a.len() >= 2
        && b.len() >= 2
        && !a
            .iter()
            .any(|x| b.iter().any(|y| x.contains(y) || y.contains(x)));
    if mismatch
        || [title, question, goal]
            .iter()
            .any(|s| has(s, &["比作", "好比", "就像", "比喻", "打个比方", "相当于"]))
    {
        add(
            "analogy",
            if mismatch {
                "正文和目标的参数名称对不上，核对是否用了未解释的代称"
            } else {
                "文案中出现类比，核对它和程序对象的关系"
            },
        );
    }
    out
}

#[derive(Serialize)]
pub struct ReadingPlan {
    book: String,
    role: &'static str,
    calls: usize,
    pub rows: Vec<ReadingRow>,
}

#[derive(Serialize)]
pub struct ReadingRow {
    pub key: String,
    card: Value,
    pub checks: Vec<ReadingCheck>,
}

pub fn reading_plan(cwd: &Path, book: &str) -> Result<ReadingPlan, String> {
    let project = crate::task_worktree::TaskWorktree::resolve_repo_root(cwd)
        .unwrap_or_else(|_| cwd.to_owned());
    let saved = snapshot(&project, book)?;
    let mut total = 0;
    let mut rows = vec![];
    for chapter in saved.outline.parts.iter().flat_map(|p| &p.chapters) {
        for (index, a) in chapter.articles.iter().enumerate() {
            let reader = a.reader.as_ref().ok_or("旧提案没有学习目标")?;
            let mut assigned = checks(&a.title, &a.question, &reader.goal);
            let mut assign = |focus, reason| {
                assigned.push(ReadingCheck {
                    focus,
                    reason,
                    role: perspective(focus).0,
                })
            };
            if rows.is_empty()
                || a.title.chars().any(|c| c.is_ascii_digit())
                || ["总是", "必然", "一定", "绝不", "只会", "永远", "不会"]
                    .iter()
                    .any(|word| a.title.contains(word))
            {
                assign(
                    "facts",
                    if rows.is_empty() {
                        "首篇核对入口行为与源码是否相符"
                    } else {
                        "标题含具体数字或强断言，核对固定版本源码"
                    },
                );
            }
            if index == 0 && !rows.is_empty() {
                assign("bridge", "新章开头，对照上篇和学习前置，检查是否缺铺垫");
            }
            total += assigned.len();
            rows.push(ReadingRow {
                key: a.key.clone(),
                card: json!({"title":a.title,"question":a.question,"goal":reader.goal}),
                checks: assigned,
            });
        }
    }
    Ok(ReadingPlan {
        book: book.into(),
        role: "mixed",
        calls: total,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguishes_a_return_contract_from_separate_actions() {
        assert!(checks(
            "文件读取",
            "返回什么？",
            "能判断返回值是什么，以及错误码是什么"
        )
        .is_empty());
        assert!(checks("读缓存", "结果如何？", "能判断成功时拿到什么，失败时交给谁").is_empty());
        assert_eq!(
            checks(
                "读文件",
                "谁写下日志，最后返回什么？",
                "能判断返回值是什么，以及错误码是什么"
            )[0]
            .focus,
            "scope"
        );
        assert_eq!(
            checks("读文件", "返回什么？", "能判断结果是什么，随后交给谁")[0].focus,
            "scope"
        );
    }

    #[test]
    fn assigns_each_dimension_once_and_keeps_unassigned_cards() {
        let list = checks(
            "为什么 API 一定会返回空值",
            "线程会感到困惑吗？谁会接收结果，随后写入什么？",
            "能说明它就像一扇门",
        );
        assert_eq!(
            list.iter().map(|c| c.focus).collect::<Vec<_>>(),
            ["actor", "terms", "scope", "spoiler", "analogy"]
        );
        assert!(checks("文件如何打开", "会使用哪个目录和哪个文件名？", "能辨认输入").is_empty());
        assert!(checks("何时返回", "取出什么，还是交给谁？", "能判断去向").is_empty());
        assert_eq!(
            checks(
                "发送数据",
                "函数收到编号和队列后，这些参数传给谁？",
                "能判断拿到地址与长度后，参数传给谁"
            )[0]
            .focus,
            "analogy"
        );
    }
}
