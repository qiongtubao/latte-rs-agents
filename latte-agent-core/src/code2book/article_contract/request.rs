//! One explicit request quantity from the approved example. Actual capacity,
//! observed output, and a different self-check scenario have distinct roles.
use super::*;
use std::sync::LazyLock;

#[derive(Debug, Serialize)]
pub(in crate::code2book) struct Request {
    source: &'static str,
    bytes: u64,
}

// Require an integral quantity and an explicit request role. Never extract
// bare numbers, infer a request from a capacity, or choose between two inputs.
fn amounts(text: &str) -> impl Iterator<Item = u64> + '_ {
    static SIZE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"([0-9]+)\s*(字节|KiB|MiB|GiB|bytes?|B)").unwrap());
    static NAMED_REQUEST: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^\s+[a-zA-Z_][a-zA-Z_0-9]*\s*请求").unwrap());
    SIZE.captures_iter(text).filter_map(|c| {
        let span = c.get(0)?;
        let before = text[..span.start()].trim_end();
        let tail = &text[span.end()..];
        let after = tail.trim_start();
        if before.ends_with(|ch: char| ch.is_ascii_alphanumeric() || ".,+-*/~≤≥><".contains(ch))
            || tail.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
        {
            return None;
        }
        let request = ["申请", "请求", "请求大小为", "申请大小为", "请求长度为"]
            .iter()
            .any(|key| before.ends_with(key))
            || ["的请求", "请求", "的申请", "申请"]
                .iter()
                .any(|key| after.starts_with(key))
            || NAMED_REQUEST.is_match(tail);
        if !request {
            return None;
        }
        let scale = match &c[2] {
            "KiB" => 1 << 10,
            "MiB" => 1 << 20,
            "GiB" => 1 << 30,
            _ => 1,
        };
        c[1].parse::<u64>().ok()?.checked_mul(scale)
    })
}

pub(in crate::code2book) fn derive(m: &Material) -> Option<Request> {
    let (source, input) = match &m.experiment {
        Some(record) => ("experiment.input", &record.input),
        None => ("coverage.condition", &m.coverage.as_ref()?.condition),
    };
    static ALTERNATIVES: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"[0-9]\s*(?:字节|KiB|MiB|GiB|bytes?|B)?\s*(?:或|和|至|到|、|~|～|-)\s*[0-9]",
        )
        .unwrap()
    });
    if ALTERNATIVES.is_match(input) {
        return None;
    }
    let mut values = amounts(input);
    let bytes = values.next()?;
    values
        .all(|other| other == bytes)
        .then_some(Request { source, bytes })
}

pub(in crate::code2book) fn conflict(m: &Material, field: &str, text: &str) -> Option<String> {
    if !matches!(
        field,
        "example_input"
            | "example_reason"
            | "example_result"
            | "introduction"
            | "explanation"
            | "recap"
    ) || (m.experiment.is_some() && matches!(field, "example_input" | "example_result"))
        || !text.contains("请求") && !text.contains("申请")
    {
        return None;
    }
    let fact = derive(m)?;
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?'])
            || [
                "对照",
                "改为",
                "换成",
                "另一个",
                "例如",
                "假如",
                "若改",
                "而非",
                "不是",
                "并非",
                "可选",
                "上限",
                "至少",
                "至多",
            ]
            .iter()
            .any(|word| sentence.contains(word))
        {
            continue;
        }
        if let Some(other) = amounts(sentence).find(|&n| n != fact.bytes) {
            return Some(format!("主示例的 {} 指定请求 {} 字节，这里写成了 {} 字节。请核对本段的请求量，区分实际容量和对照输入。",fact.source,fact.bytes,other));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn material(condition: &str) -> Material {
        let vars = article_repair::tests::fixture();
        let mut m: Value = decode(&vars["material"]).unwrap();
        m["coverage"] = json!({"condition":condition,"observe":"检查执行结果","stages":["state"]});
        serde_json::from_value(m).unwrap()
    }

    #[test]
    fn primary_quantity_is_shared_but_comparisons_and_output_are_independent() {
        let m = material("在同一线程首次申请 64 字节，中间不做其他分配。");
        for field in [
            "introduction",
            "explanation",
            "example_input",
            "example_reason",
            "example_result",
            "recap",
        ] {
            let error = conflict(&m, field, "接上一步：63 字节的请求在这里已经未命中。").unwrap();
            assert!(error.contains("64 字节") && error.contains("63 字节"));
        }
        for text in [
            "64 字节 malloc 请求，实际容量为 128 字节。",
            "申请 64 字节，命中 128 字节档。",
            "若改为请求 128 字节，结果如何？",
            "对照组申请 32 字节。",
            "并非申请 63 字节。",
            "1.5 字节的请求",
            "申请 64 字节，申请大小为 64 B",
        ] {
            assert!(conflict(&m, "explanation", text).is_none(), "{text}");
        }
        assert!(conflict(&m, "answer", "请求 128 字节").is_none());
        assert!(conflict(&material("申请 1 KiB"), "recap", "请求 1024 字节").is_none());
        assert!(derive(&material("先申请 64 字节，再请求 32 字节")).is_none());
        assert!(derive(&material("容量 64 字节，按 16 字节对齐")).is_none());
        assert!(derive(&material("申请 32 字节或 64 字节")).is_none());
        assert!(conflict(&m, "example_reason", "一次 63 字节 allocate 请求").is_some());
    }

    #[test]
    fn reviewer_cannot_introduce_a_different_request_in_a_replacement() {
        let m = material("本次请求 64 字节");
        let finding = |advice: &str| {
            format!("VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「根据当前分支」「free(x);」影响：请求量不一致。建议：{advice}")
        };
        let check = |s: &str| article_findings::evidence::repair_conflict(&m, &serde_json::Value::Null, &finding(s));
        assert!(check("改为：请求 63 字节").unwrap().contains("64 字节"));
        assert!(check("把「请求 63 字节」改为「请求 64 字节」").is_none());
    }

    #[test]
    fn experiment_input_has_priority_and_rejection_targets_only_the_changed_field() {
        let mut m = material("请求 32 字节");
        m.experiment = Some(
            serde_json::from_value(json!({"article":"book/ch/alloc","revision":"abc",
            "probe_sha256":"a".repeat(64),"input":"申请 64 字节","result":"申请 32 字节"}))
            .unwrap(),
        );
        assert_eq!(derive(&m).unwrap().bytes, 64);
        assert!(conflict(&m, "example_result", "申请 32 字节").is_none());
        let mut issues = article_repair::Failure::default();
        check_paragraph("explanation", "本次申请 32 字节的内存。", &m, &mut issues);
        assert!(issues.only_explanation());
        assert!(issues.reason().contains("experiment.input"));
    }
}
