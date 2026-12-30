//! Archive the outgoing edition under the book lock, before the journal
//! installs the replacement. History is never evidence for a new approval.
use super::*;

pub(in crate::code2book) enum Request<'a> {
    List,
    Show(&'a str),
    Restore(&'a str),
}

pub(in crate::code2book) fn request(topic: &str) -> Option<(Request<'_>, &str)> {
    let (cmd, args) = topic.trim().split_once(' ')?;
    match cmd {
        "--history" => Some((Request::List, args.trim())),
        "--show" | "--restore" => {
            let (hash, reference) = args.trim().split_once(' ')?;
            Some((
                if cmd == "--show" {
                    Request::Show(hash)
                } else {
                    Request::Restore(hash)
                },
                reference.trim(),
            ))
        }
        _ => None,
    }
}

fn directory(reference: &str) -> Result<String, String> {
    let (id, ch, key) = article_ref(reference)?;
    if reference != format!("{id}/{ch}/{key}") {
        return Err("无效的版本引用".into());
    }
    Ok(format!(".latte/code2book/{id}/history/{ch}/{key}"))
}

fn valid(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    reference: String,
    receipt: String,
    markdown: Option<String>,
    advice: Option<String>,
}

fn read(cwd: &Path, reference: &str, hash: &str) -> Result<Snapshot, String> {
    if !valid(hash) {
        return Err("请输入完整的历史版本号".into());
    }
    let path = format!("{}/{hash}.json", directory(reference)?);
    let bytes = read_regular(cwd, &path)?.ok_or("找不到历史版本")?;
    if sha256(&bytes) != hash {
        return Err("历史版本内容已变化，拒绝使用".into());
    }
    let saved: Snapshot = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if saved.reference != reference {
        return Err("历史版本不属于本篇文章".into());
    }
    Ok(saved)
}

fn advice_path(reference: &str) -> Result<String, String> {
    let (id, ch, key) = article_ref(reference)?;
    Ok(format!(".latte/code2book/{id}/advisories/{ch}/{key}.json"))
}

pub(super) fn archive(cwd: &Path, reference: &str, incoming: &str) -> Result<(), String> {
    let (id, ch, key) = article_ref(reference)?;
    let Some(bytes) = read_regular(cwd, &published_draft(id, ch, key))? else {
        return Ok(());
    };
    if bytes == incoming.as_bytes() {
        return Ok(());
    }
    let Ok(receipt) = String::from_utf8(bytes) else {
        return Ok(());
    };
    let Ok(value) = decode::<Value>(&receipt) else {
        return Ok(());
    };
    if !verified_blocks(&value)? {
        return Ok(());
    }
    let base = sha256(receipt.as_bytes());
    let advice = read_regular(cwd, &advice_path(reference)?)?
        .and_then(|b| String::from_utf8(b).ok())
        .filter(|s| {
            decode::<Value>(s).is_ok_and(|v| v["base"] == base && v["article"] == reference)
        });
    let markdown =
        read_regular(cwd, &paths(id, ch, key).0)?.and_then(|b| String::from_utf8(b).ok());
    let raw = encode(&Snapshot {
        reference: reference.into(),
        receipt,
        markdown,
        advice,
    })?;
    let path = format!("{}/{}.json", directory(reference)?, sha256(raw.as_bytes()));
    match read_regular(cwd, &path)? {
        None => atomic_write(cwd, &path, &raw),
        Some(old) if old == raw.as_bytes() => Ok(()),
        _ => Err("历史版本发生变化，已停止替换".into()),
    }
}

pub(super) fn advice(
    cwd: &Path,
    pending: &Pending,
    version: &str,
) -> Result<(String, String), String> {
    let saved = read(cwd, &pending.topic, version)?;
    if saved.receipt != encode(&pending.receipt)? {
        return Err("待恢复版本与发布记录不符".into());
    }
    let empty =
        json!({"article":pending.topic,"base":sha256(saved.receipt.as_bytes()),"entries":[]});
    Ok((
        advice_path(&pending.topic)?,
        saved.advice.unwrap_or(encode(&empty)?),
    ))
}

pub(in crate::code2book) fn execute(
    cwd: &Path,
    book: &Book,
    reference: &str,
    request: Request<'_>,
    wf: &crate::workflow::WorkflowDef,
) -> Result<String, String> {
    let (id, ch, key) = article_ref(reference)?;
    let dir = directory(reference)?;
    let md = paths(id, ch, key).0;
    let header = format!("BOOK_ARTICLE: {md}\n");
    match request {
        Request::List => {
            let root = output_target(cwd, &format!("{dir}/index"))?;
            let mut rows = Vec::new();
            for entry in std::fs::read_dir(root.parent().unwrap()).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let name = entry.file_name();
                let Some(hash) = name
                    .to_str()
                    .and_then(|s| s.strip_suffix(".json"))
                    .filter(|s| valid(s))
                else {
                    continue;
                };
                let saved = read(cwd, reference, hash)?;
                let draft: Draft = decode(&saved.receipt)?;
                rows.push((
                    entry.metadata().and_then(|x| x.modified()).ok(),
                    format!("- `{hash}` {}", escape(&draft.recap)),
                ));
            }
            rows.sort_by(|a, b| b.cmp(a));
            let mut out = format!("{header}当前稿 [{md}]({md}) · {} 个历史版本\n", rows.len());
            for (_, line) in rows {
                let _ = writeln!(out, "{line}");
            }
            let _=write!(out,"查看 `/book-write --show <版本号> {reference}`，恢复 `/book-write --restore <版本号> {reference}`。");
            Ok(out)
        }
        Request::Show(hash) => {
            let saved = read(cwd, reference, hash)?;
            let content = saved.markdown.ok_or("该版本没有留存 Markdown")?;
            let name = format!("docs/books/{id}/chapters/{ch}/{key}.version-{hash}.md");
            match read_regular(cwd, &name)? {
                None => atomic_write(cwd, &name, &content)?,
                Some(old) if old != content.as_bytes() => {
                    return Err("历史预览已被编辑，保留原文件".into())
                }
                _ => (),
            }
            Ok(format!("{header}查看[历史稿 {hash}]({name})，当前稿未变。"))
        }
        Request::Restore(hash) => {
            let saved = read(cwd, reference, hash)?;
            let (m, _, inputs, _) = prepare_article(cwd, reference, book, wf)?;
            let receipt: Value = decode(&saved.receipt)?;
            if receipt["_write_inputs"] != inputs || !verified_blocks(&receipt)? {
                return Err("历史稿的源码、写作规则或上游输入已变化，不能直接恢复".into());
            }
            check_seal(cwd, id, book, key, &receipt)?;
            let draft = authenticate(&saved.receipt, &receipt, &m)?;
            callback::check_body(&m, &draft.followups, &draft.explanation)?;
            article_contract::check_submission(&draft, &m).map_err(|e| e.reason())?;
            let pending = Pending {
                topic: reference.into(),
                receipt,
                restore: Some(hash.into()),
            };
            commit(cwd, id, book, &pending, &m, &draft)?;
            Ok(format!("{header}已恢复历史稿 {hash} · [{md}]({md})。已有后续篇目可用 `/book-write --incremental {id}` 复核依赖。"))
        }
    }
}
