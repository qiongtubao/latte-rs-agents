//! Annotate only the statements tied to the verified callback chart.
//! Attributes preceding the type are not evidence of inlining or success.
use super::*;

impl Chart<'_> {
    fn header(&self, m: &Material) -> Option<[String; 2]> {
        let [first, second, ..] = m.code.as_slice() else {
            return None;
        };
        let ty = first.trim().strip_suffix('*')?.trim_end();
        let decorators = ty.strip_suffix("void")?;
        if !decorators.is_empty()
            && (!decorators.ends_with(char::is_whitespace)
                || !decorators.split_whitespace().all(|word| {
                    matches!(word, "static" | "inline")
                        || (identifier(word)
                            && word.ends_with("_INLINE")
                            && word == word.to_ascii_uppercase())
                }))
        {
            return None;
        }
        let raw = format!("void *\n{}\n}}", second.trim());
        let tree = return_facts::parse_c(&raw)?;
        let function = return_facts::definition(&tree, &raw, &m.symbol)?;
        let body = function.child_by_field_name("body")?;
        if body.named_child_count() != 0 || !second.trim_end().ends_with('{') {
            return None;
        }
        let params = argument_paths::parameters(function)?;
        let [value, callback] = params.as_slice() else {
            return None;
        };
        let name = self.call.split_once('(')?.0;
        let compact = |node: &tree_sitter::Node<'_>| {
            raw[node.byte_range()]
                .split_whitespace()
                .collect::<String>()
        };
        if value.child_by_field_name("declarator")?.kind() != "identifier"
            || compact(value) != format!("size_t{}", self.value)
            || ![
                format!("void*({name})(size_t)"),
                format!("void*(*{name})(size_t)"),
            ]
            .contains(&compact(callback))
        {
            return None;
        }
        Some([
            format!("{} 的返回类型是 void *，表示返回一个指针。仅凭类型还看不出它会返回哪个地址。",m.symbol),
            format!("{} 接收两个参数。{} 是 size_t 类型的值，{name} 是函数指针。接收指针时还没有调用它。",m.symbol,self.value),
        ])
    }

    pub(in crate::code2book) fn notes(&self, m: &Material) -> BTreeMap<usize, String> {
        let mut notes = BTreeMap::new();
        if let Some([result, params]) = self.header(m) {
            notes.insert(m.start_line, result);
            notes.insert(m.start_line + 1, params);
        }
        notes.insert(
            self.first_exit - 1,
            format!(
                "先看 {}。若它为假，&& 会跳过 {}。只有前者为真、后者为假，才会进入下面的返回分支。",
                self.left, self.negated
            ),
        );
        notes.insert(self.second_exit-1,format!(
            "先看 {} 是否超过 {}。超限时 || 会跳过判空。未超限时，只有 {} 为 NULL 才进入返回分支。",self.value,self.limit,self.pointer));
        for line in [self.first_exit, self.second_exit] {
            notes.insert(
                line,
                format!(
                    "调用 {}，将这次调用的结果直接交回调用方，本次 {} 到此结束。",
                    self.call, m.symbol
                ),
            );
        }
        notes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn material() -> Material {
        let mut m = super::super::tests::material();
        m.start_line -= 1;
        m.code.insert(0, "PROJECT_INLINE void *".into());
        m
    }

    #[test]
    fn header_and_exits_are_tied_to_the_callback_not_allocation_semantics() {
        let m = material();
        let notes = &article_batches::note_plan(&m).fixed;
        assert!(notes[&41].contains("void *"));
        assert!(notes[&42].contains("slow 是函数指针"));
        assert!(notes[&43].contains("跳过 initialized()"));
        assert!(notes[&47].contains("超限时 || 会跳过判空"));
        for site in [44, 48] {
            assert!(notes[&site].contains("slow(n)"));
            assert!(article_contract::ArticleContract::fixed_note(
                &m,
                site,
                &json!(notes[&site])
            ));
        }
        assert!(!notes
            .values()
            .any(|s| s.contains("失败") || s.contains("缓存")));
    }

    #[test]
    fn unknown_return_type_or_parameter_never_inherits_a_void_pointer_note() {
        for (i, s) in [
            (0, "int *"),
            (0, "other_void *"),
            (0, "void **"),
            (1, "dispatch(int n, void *(slow)(size_t)) {"),
        ] {
            let mut m = material();
            m.code[i] = s.into();
            let notes = chart(&m).unwrap().notes(&m);
            assert!(!notes.contains_key(&41) && !notes.contains_key(&42));
        }
    }
}
