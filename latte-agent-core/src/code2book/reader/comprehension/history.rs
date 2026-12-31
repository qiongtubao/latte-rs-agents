//! Read only on request. Never map a historical T1 to today's T1 by position.
use super::*;

pub(in crate::code2book) fn history(
    cwd: &Path,
    id: &str,
    ch: &str,
    key: &str,
    token: &str,
) -> Result<Value, String> {
    let _guard = publication::lock(cwd, id)?;
    let input = current(cwd, id, ch, key, token)?;
    let now = input
        .previous
        .as_ref()
        .filter(|r| r.stamp == input.stamp)
        .ok_or("当前版本尚未验收")?;
    let dir = format!(".latte/code2book/{id}/comprehension-history/{ch}/{key}");
    let mut folder = cwd.to_owned();
    for part in Path::new(&dir).components() {
        folder.push(part);
        match folder.symlink_metadata() {
            Ok(m) if m.is_dir() => (),
            Ok(_) => return Err("验收历史目录不可用".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!([])),
            Err(e) => return Err(e.to_string()),
        }
    }
    let mut files = vec![];
    for entry in folder.read_dir().map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(digest) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
            continue;
        };
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let meta = entry.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.len() > 2_000_000 {
            return Err("验收历史文件不可用".into());
        }
        files.push((
            meta.modified().map_err(|e| e.to_string())?,
            digest.to_owned(),
        ));
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    let mut rows = vec![];
    for (time, digest) in files.into_iter().take(10) {
        let old: Report =
            board_context::read(cwd, &format!("{dir}/{digest}.json"))?.ok_or("历史记录已变化")?;
        if hash(&old)? != digest {
            return Err("历史记录摘要不匹配".into());
        }
        let same = old.stamp == now.stamp;
        let checks = old.checks.iter().map(|(id,check)| {
            let term = old.terms.get(id).cloned().or_else(|| {
                if same {input.data["rubric"][id]["term"].as_str().map(str::to_owned)} else {None}
            });
            let next = now.checks.get(id).filter(|_|same).map(|c| &c.label);
            json!({"id":id,"term":term,"label":check.label,"reason":check.reason,"next":next,"dispute":old.disputes.get(id)})
        }).collect::<Vec<_>>();
        rows.push(json!({"at":time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
            "same":same,"same_answer":hash(&old.learner)?==hash(&now.learner)?,
            "novice":old.novice,"teacher":old.teacher,"learner":old.learner,"checks":checks,"repair":old.repair.is_some(),
            "retest":old.repair.as_ref().and_then(revision::trial_summary)}));
    }
    Ok(Value::Array(rows))
}
