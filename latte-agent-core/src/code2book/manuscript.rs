//! Human revisions are separate from machine-approved publication receipts.
use super::*;
use std::io::Read;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    base: String,
    version: u64,
    status: String,
    note: String,
    markdown: String,
}

pub fn manuscript(
    cwd: &Path,
    book: &str,
    chapter: &str,
    article: &str,
    edit: Option<Revision>,
) -> Result<Value, String> {
    if ![book, chapter, article].iter().all(|s| key(s)) {
        return Err("无效篇目标识".into());
    }
    let saved: Book = board_context::read(cwd, &book_store(book))?.ok_or("大纲不存在")?;
    if !saved
        .outline
        .parts
        .iter()
        .flat_map(|p| &p.chapters)
        .any(|c| c.key == chapter && c.articles.iter().any(|a| a.key == article))
    {
        return Err("篇目不属于本章".into());
    }
    let _guard = if edit.is_some() {
        Some(publication::lock(cwd, book)?)
    } else {
        None
    };
    let mut original = String::new();
    board_context::open(cwd, &paths(book, chapter, article).0)?
        .ok_or("正文尚未生成")?
        .take(1048577)
        .read_to_string(&mut original)
        .map_err(|e| e.to_string())?;
    if original.len() > 1048576 {
        return Err("正文超过 1 MiB".into());
    }
    let base = publication::sha256(original.as_bytes());
    // An updated original starts a new revision stream. Old work remains on disk.
    let path = format!(".latte/code2book/{book}/manual/{chapter}/{article}/{base}.json");
    let mut current: Revision = board_context::read(cwd, &path)?.unwrap_or_else(|| Revision {
        base: base.clone(),
        version: 0,
        status: "draft".into(),
        note: String::new(),
        markdown: original.clone(),
    });
    if current.base != base {
        return Err("修订稿版本不匹配".into());
    }
    if let Some(mut incoming) = edit {
        check_edit(&current, &incoming)?;
        incoming.version = incoming.version.checked_add(1).ok_or("版本号溢出")?;
        atomic_write(
            cwd,
            &path,
            &serde_json::to_string(&incoming).map_err(|e| e.to_string())?,
        )?;
        current = incoming;
    }
    Ok(json!({"original":original,"revision":current}))
}

fn check_edit(current: &Revision, incoming: &Revision) -> Result<(), String> {
    if incoming.base != current.base || incoming.version != current.version {
        return Err("原文或修订稿已有变化，请先下载本地修改再重新打开".into());
    }
    if !matches!(incoming.status.as_str(), "draft" | "revise" | "accepted")
        || incoming.markdown.trim().is_empty()
        || incoming.markdown.contains('\0')
        || incoming.markdown.len() > 1048576
        || incoming.note.chars().count() > 2000
        || (incoming.status == "revise" && incoming.note.trim().is_empty())
    {
        return Err("请检查正文和审核状态，要求修改时须填写意见".into());
    }
    Ok(())
}

#[test]
fn revision_rejects_stale_or_invalid_reviews() {
    let make = || Revision {
        base: "source".into(),
        version: 2,
        status: "draft".into(),
        markdown: "原文".into(),
        note: String::new(),
    };
    let mut edit = make();
    edit.status = "revise".into();
    assert!(check_edit(&make(), &edit).is_err());
    edit.note = "先解释输入".into();
    assert!(check_edit(&make(), &edit).is_ok());
    edit.version = 1;
    assert!(check_edit(&make(), &edit).is_err());
    edit.version = 2;
    edit.base = "other".into();
    assert!(check_edit(&make(), &edit).is_err());
}
