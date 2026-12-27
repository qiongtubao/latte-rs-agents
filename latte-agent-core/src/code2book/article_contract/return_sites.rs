//! A guard return and the return after it play different roles. Reuse
//! the pinned two-exit proof, never infer roles from line ordering alone.
use super::*;
use std::sync::LazyLock;

pub(in crate::code2book) struct Sites {
    pub guard: usize,
    pub early: usize,
    pub terminal: usize,
}

impl Sites {
    pub(in crate::code2book) fn describe(&self) -> String {
        format!(
            "第 {} 行的条件成立时，函数在第 {} 行提前返回。条件不成立时，函数在末尾的第 {} 行返回。",
            self.guard, self.early, self.terminal
        )
    }

    fn edits(&self, source: &str, text: &str) -> Vec<(std::ops::Range<usize>, String)> {
        static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"第\s*(?<first>[0-9]+)\s*行",
                r"(?:\s*(?:和|与|、|及)\s*第\s*(?<second>[0-9]+)\s*行\s*(?:各有一次|均为|都是|都属于)|",
                r"\s*(?:是|为|属于|的|有一次)?)",
                r"\s*(?<kind>提前返回|末尾返回)"
            )).unwrap()
        });
        // An explicitly named file can be outside the bounded evidence
        // window. A bare basename is not enough to prove a path match.
        static FILE: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"[a-zA-Z0-9_./-]+\.[a-zA-Z][a-zA-Z0-9_]*").unwrap()
        });
        let mut edits = Vec::new();
        let mut offset = 0;
        for sentence in text.split_inclusive(['。', '！', '？', '\n']) {
            let start = offset;
            offset += sentence.len();
            // Quoted examples, questions and corrections are not assertions.
            if FILE.find_iter(sentence).any(|file| file.as_str() != source)
                || sentence.contains(['？', '?', '“', '”', '「', '」', '"', '`'])
                || [
                    "不是",
                    "并非",
                    "不能",
                    "不应",
                    "错误",
                    "误以为",
                    "否定",
                    "是否",
                    "能否",
                    "不算",
                    "并不",
                    "没有",
                    "不要",
                    "不正确",
                    "不对",
                    "误称",
                ]
                .iter()
                .any(|s| sentence.contains(s))
            {
                continue;
            }
            for hit in CLAIM.captures_iter(sentence) {
                let span = hit.get(0).unwrap();
                let tail = sentence[span.end()..].trim_start();
                if !tail.is_empty()
                    && !tail.starts_with(['，', '。', '；', ',', ';', '！', '、', '\n'])
                {
                    continue;
                }
                let Ok(first) = hit["first"].parse::<usize>() else {
                    continue;
                };
                let replacement = if let Some(second) = hit.name("second") {
                    let Ok(second) = second.as_str().parse::<usize>() else {
                        continue;
                    };
                    if (first, second) != (self.early, self.terminal)
                        && (second, first) != (self.early, self.terminal)
                    {
                        continue;
                    }
                    // Preserve the order of the cited lines and any text
                    // referring to the former or latter site.
                    let role = |line| {
                        if line == self.early {
                            "提前返回"
                        } else {
                            "在函数末尾返回"
                        }
                    };
                    format!(
                        "第 {first} 行{}，第 {second} 行{}",
                        role(first),
                        role(second)
                    )
                } else {
                    let actual = if first == self.early {
                        "提前返回"
                    } else if first == self.terminal {
                        "末尾返回"
                    } else {
                        continue;
                    };
                    if &hit["kind"] == actual {
                        continue;
                    }
                    let span = hit.name("kind").unwrap();
                    edits.push((start + span.start()..start + span.end(), actual.to_owned()));
                    continue;
                };
                edits.push((start + span.start()..start + span.end(), replacement));
            }
        }
        edits
    }
}

fn proof(m: &Material, text: &str) -> Option<Sites> {
    if !text.contains("提前返回") && !text.contains("末尾返回") {
        return None;
    }
    let sites = m.branch_prediction.as_ref()?.return_sites()?;
    if [sites.early, sites.terminal]
        .iter()
        .any(|&line| locations::overlaps_other_file(m, line))
    {
        return None;
    }
    Some(sites)
}

pub(in crate::code2book) fn conflict(m: &Material, text: &str) -> Option<String> {
    let sites = proof(m, text)?;
    (!sites.edits(&m.source_path, text).is_empty()).then(|| sites.describe())
}

pub(in crate::code2book) fn correct(m: &Material, text: &mut String) -> bool {
    let Some(sites) = proof(m, text) else {
        return false;
    };
    let edits = sites.edits(&m.source_path, text);
    let changed = !edits.is_empty();
    for (range, replacement) in edits.into_iter().rev() {
        text.replace_range(range, &replacement);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_rewrite_claims_bound_to_the_two_known_sites() {
        let sites = Sites {
            guard: 8,
            early: 9,
            terminal: 12,
        };
        for text in [
            "第 9 行和第 12 行各有一次提前返回。",
            "第12行与第9行都是末尾返回。",
            "第 12 行是提前返回。",
            "sample.c 第12行是提前返回。",
            "第9行属于末尾返回。",
        ] {
            assert_eq!(sites.edits("sample.c", text).len(), 1, "{text}");
        }
        for text in [
            "第 9 行是提前返回。第 12 行是末尾返回。",
            "第 12 行不是提前返回。",
            "other.c 第 12 行是提前返回。",
            "src/sample.c 第 12 行是提前返回。",
            "第12行提前返回的说法不正确。",
            "第12行提前返回吗",
            "第12行提前返回之前要检查输入。",
            "第 12 行是提前返回吗？",
            "不能说第12行是提前返回。",
            "“第 12 行提前返回”是错误的。",
            "第 9 行和第 14 行各有一次提前返回。",
            "第 9 行提前返回，第 12 行不会执行。",
        ] {
            assert!(sites.edits("sample.c", text).is_empty(), "{text}");
        }
    }
}
