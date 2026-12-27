//! Check joins against the approved text. Never trim matching words from
//! the model's answer: they may form part of a name or change the meaning.
use super::TermEdit;

fn echo<'a>(left: &'a str, right: &str) -> Option<&'a str> {
    let left = left.trim_end();
    let right = right.trim_start();
    if let Some(mark) = left.chars().next_back() {
        if "，。；：、！？".contains(mark) && right.starts_with(mark) {
            return Some(&left[left.len() - mark.len_utf8()..]);
        }
    }
    // Bound the search to the join, and match ASCII words only in full.
    left.char_indices()
        .rev()
        .take(48)
        .skip(1)
        .filter_map(|(i, _)| {
            let word = &left[i..];
            let tail = right.strip_prefix(word)?;
            let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
            if word.chars().all(ident) {
                return (word.len() >= 3
                    && !left[..i].ends_with(ident)
                    && !tail.starts_with(ident))
                .then_some(word);
            }
            word.chars()
                .all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
                .then_some(word)
        })
        .last()
}

// A fragment in a definition can turn an action into a second definition:
// “一种队列，用来保存请求” -> “一种队列，保存请求的队列”.
// Require a classifier and a repeated noun at the end of the new clause.
fn repeated_head<'a>(prefix: &str, text: &'a str, suffix: &str) -> Option<&'a str> {
    let lead = prefix.trim_end().strip_suffix(['，', ','])?;
    if !suffix.trim_start().is_empty() && !suffix.trim_start().starts_with(['。', '；', ';']) {
        return None;
    }
    let (_, noun) = text.trim().rsplit_once('的')?;
    if !(2..=8).contains(&noun.chars().count())
        || !noun.chars().all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
    {
        return None;
    }
    let clause = lead.rsplit(['。', '，', '；', ',', ';']).next()?;
    ["一个", "一种"]
        .iter()
        .any(|marker| {
            clause.rsplit_once(marker).is_some_and(|(_, name)| {
                // A shared prefix is not a shared head: a request queue
                // can legitimately hold a client's requests.
                matches!(
                    name.trim().strip_prefix(noun),
                    Some("" | "配置项" | "选项" | "参数")
                )
            })
        })
        .then_some(noun)
}

impl TermEdit {
    pub(super) fn check_context(&self, text: &str) -> Result<(), String> {
        for (now, before) in [
            (echo(&self.prefix, text), echo(&self.prefix, &self.original)),
            (echo(text, &self.suffix), echo(&self.original, &self.suffix)),
        ] {
            if let Some(word) = now.filter(|word| Some(*word) != before) {
                return Err(format!("替换片段与相邻原文重复了「{word}」。只提交中间缺少的文字，保留原文中的那一份。"));
            }
        }
        if let Some(noun) = repeated_head(&self.prefix, text, &self.suffix) {
            if repeated_head(&self.prefix, &self.original, &self.suffix) != Some(noun) {
                return Err(format!("前文已经定义了「{noun}」，替换后又以「的{noun}」结尾。请沿用原片段的动作描述，说明它做什么。"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn edit(prefix: &str, original: &str, suffix: &str) -> TermEdit {
        TermEdit {
            prefix: prefix.into(),
            original: original.into(),
            suffix: suffix.into(),
            inline: true,
        }
    }

    #[test]
    fn only_new_echoes_at_either_join_are_rejected() {
        let span = edit("发送前必须", "校验", "请求内容。");
        for bad in ["必须检查", "检查请求"] {
            assert!(span.apply(&json!(bad)).is_err(), "{bad}");
        }
        assert_eq!(
            span.apply(&json!("检查")).unwrap(),
            "发送前必须检查请求内容。"
        );
        assert!(edit("输入，", "读取", "，再退出。")
            .apply(&json!("读取，"))
            .is_err());
        assert!(edit("调用 send_data ", "传入", "参数。")
            .apply(&json!("send_data 传入"))
            .is_err());
        assert!(edit("调用 resend_data ", "传入", "参数。")
            .apply(&json!("send_data 传入"))
            .is_ok());
        assert!(edit("工作线程", "线程入口", "。")
            .check_context("线程函数")
            .is_ok());
    }

    #[test]
    fn a_repeated_definition_differs_from_an_object_with_a_shared_prefix() {
        let queue = edit("这是一种队列，", "保存任务", "；按序取出。");
        assert!(queue.apply(&json!("用来保存任务的队列")).is_err());
        assert!(queue.apply(&json!("按提交顺序保存任务")).is_ok());
        let option = edit("服务的一个超时配置项，", "指定等待时间", "。");
        assert!(option.apply(&json!("控制请求等待的超时")).is_err());
        assert!(edit("一个请求队列，", "保存数据", "。")
            .apply(&json!("保存客户端的请求"))
            .is_ok());
        assert!(edit("一个队列，", "保存数据的队列", "。")
            .apply(&json!("保存请求的队列"))
            .is_ok());
    }
}
