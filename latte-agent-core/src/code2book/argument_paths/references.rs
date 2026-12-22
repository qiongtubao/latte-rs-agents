// Article-local citations are derived from verified rows, never from a
// model-supplied lookup table. Ordinals exist only in the rendered edition.
use super::*;

pub(in crate::code2book) const PREFIX: &str = "【实参#";

pub(in crate::code2book) fn catalog(m: &Material) -> BTreeMap<String, usize> {
    let mut refs = BTreeMap::new();
    let Some(paths) = &m.argument_paths else {
        return refs;
    };
    for (i, (input, row, _)) in examples(paths, &m.symbol).enumerate() {
        let identity = json!([
            m.revision,
            m.source_path,
            m.symbol,
            input["position"],
            input["parameter"],
            row
        ]);
        let digest = publication::sha256(identity.to_string().as_bytes());
        let key = format!("{PREFIX}{}】", &digest[..12]);
        // Never resolve an ambiguous reference, even on duplicate input.
        refs.entry(key).and_modify(|n| *n = 0).or_insert(i + 1);
    }
    refs.retain(|_, n| *n != 0);
    refs
}

pub(in crate::code2book) fn resolve(
    m: &Material,
    text: &str,
    display: bool,
) -> Result<String, String> {
    let refs = catalog(m);
    let mut result = String::new();
    let mut rest = text;
    while let Some((before, tail)) = rest.split_once(PREFIX) {
        result.push_str(before);
        let (id, after) = tail.split_once('】').ok_or("实参引用缺少右括号")?;
        let n = refs
            .get(&format!("{PREFIX}{id}】"))
            .ok_or("实参引用不存在或已过期，请从当前 argument_refs 选择引用或移除该标记")?;
        if display {
            let _ = write!(result, "（见参数传递示例 {n}）");
        }
        rest = after;
    }
    result.push_str(rest);
    Ok(result)
}

pub(in crate::code2book) fn check<'a>(
    m: &Material,
    field: &str,
    text: &'a str,
) -> Result<std::borrow::Cow<'a, str>, String> {
    if !text.contains(PREFIX) {
        return Ok(text.into());
    }
    if !matches!(field, "example_reason" | "explanation") {
        return Err("实参引用仅用于 example_reason 和 explanation".into());
    }
    Ok(resolve(m, text, false)?.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Material, Draft) {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.argument_paths = Some(json!({
            "parameter":"ready", "position":1,
            "paths":[
                {"from":["large",4,1,false],"from_path":"src/a.c","via":["relay",2,"flag"],"via_path":"b.c"},
                {"from":["small",5,1,true],"from_path":"src/a.c","via":["relay",2,"flag"],"via_path":"b.c"}
            ],
            "additional_inputs":[{"parameter":"slot","position":2,"paths":[
                {"from":["large",4,2,"n"],"from_path":"src/a.c","via":["relay",2,"id"],"via_path":"b.c","parameter_position":1}
            ]}]
        }));
        (m, decode(&vars["article_draft"]).unwrap())
    }

    #[test]
    fn references_follow_their_rows_in_both_formats_and_receipts() {
        let (mut m, mut d) = fixture();
        let refs = catalog(&m);
        let key = |n| refs.iter().find(|(_, i)| **i == n).unwrap().0;
        d.explanation.push_str(key(1));
        d.example_reason.push_str(key(3));
        m.argument_paths.as_mut().unwrap()["paths"]
            .as_array_mut()
            .unwrap()
            .reverse();
        validate_draft(&compact(&d).unwrap(), &m).unwrap();
        let (md, html) = render_article(&m, &d);
        article_blocks::verify(&md, &m, &d).unwrap();
        let damaged = md.replace("示例 2　large", "示例 2　other");
        assert!(article_blocks::verify(&damaged, &m, &d).is_err());
        for page in [md, html] {
            assert!(!page.contains(PREFIX));
            assert!(page.contains("见参数传递示例 2"));
            assert!(page.contains("见参数传递示例 3"));
            assert!(page.contains("示例 2　large"));
        }
        let receipt = article_blocks::receipts(&json!({}), &d, &m).unwrap();
        let rendered = "根据当前分支判断是否提前返回（见参数传递示例 2）";
        assert_eq!(
            receipt["entries"]["explanation"]["content_sha256"],
            publication::sha256(rendered.as_bytes())
        );
    }

    #[test]
    fn stale_ambiguous_and_incomplete_references_do_not_authorize_prose() {
        let (mut m, mut d) = fixture();
        let refs = catalog(&m);
        let key = refs.iter().find(|(_, i)| **i == 1).unwrap().0;
        let original = d.explanation.clone();
        for bad in [
            key.clone(),
            format!("{original}{PREFIX}unknown】"),
            format!("{original}{PREFIX}"),
        ] {
            d.explanation = bad;
            assert!(
                validate_draft(&compact(&d).unwrap(), &m)
                    .unwrap_err()
                    .contains("explanation")
            );
        }
        d.explanation = format!("src/a.c:4 传入 flag=true{key}。");
        assert!(
            validate_draft(&compact(&d).unwrap(), &m)
                .unwrap_err()
                .contains("flag=false")
        );
        d.explanation = format!("{original}{key}");
        let paths = m.argument_paths.as_mut().unwrap();
        paths["paths"][1] = paths["paths"][0].clone();
        assert!(!catalog(&m).contains_key(key));
        m.argument_paths.as_mut().unwrap()["paths"]
            .as_array_mut()
            .unwrap()
            .pop();
        m.revision.push('1');
        assert!(
            validate_draft(&compact(&d).unwrap(), &m)
                .unwrap_err()
                .contains("过期")
        );
        let (md, _) = render_article(&m, &d);
        assert!(article_blocks::verify(&md, &m, &d).is_err());
    }
}
