use super::*;

#[derive(Deserialize)]
struct Asset {
    file: String,
    revision: String,
}

fn read(path: &Path, max: u64) -> Result<Vec<u8>, String> {
    let meta = path
        .symlink_metadata()
        .map_err(|e| format!("读取资源 {}：{e}", path.display()))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max {
        return Err(format!("资源类型或大小无效：{}", path.display()));
    }
    std::fs::read(path).map_err(|e| e.to_string())
}

fn valid(ext: &str, data: &[u8]) -> bool {
    match ext {
        "png" => data.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" | "jpeg" => data.starts_with(b"\xff\xd8\xff"),
        "gif" => data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"),
        "webp" => data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP"),
        "pdf" => data.starts_with(b"%PDF-"),
        "txt" => std::str::from_utf8(data).is_ok() && !data.contains(&0),
        _ => false,
    }
}

impl Edition {
    pub(super) fn attach(
        &mut self,
        cwd: &Path,
        topic: &str,
        revision: &str,
        md: &mut String,
        html: &mut String,
        packaged_only: bool,
    ) -> Result<(), String> {
        let (id, chapter, article) = article_ref(topic)?;
        let mut dir = cwd.to_path_buf();
        for part in [".latte", "code2book", id, "assets", chapter, article] {
            dir.push(part);
            match dir.symlink_metadata() {
                Ok(meta) if meta.is_dir() => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                _ => return Err(format!("资源目录不可用：{}", dir.display())),
            }
        }
        let mut refs = BTreeSet::new();
        for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                refs.insert(path);
            }
            if refs.len() > 64 {
                return Err(format!("{topic} 资源数量超过 64 个"));
            }
        }
        let mut extra = String::new();
        for path in refs {
            let label = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if label.trim().is_empty()
                || label.chars().count() > 60
                || !label
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
            {
                return Err(format!("无效资源标题：{label}"));
            }
            let asset: Asset =
                serde_json::from_slice(&read(&path, 4096)?).map_err(|e| format!("{label}：{e}"))?;
            let (digest, ext) = asset.file.split_once('.').ok_or("资源文件缺少扩展名")?;
            if asset.revision != revision
                || digest.len() != 64
                || !digest.bytes().all(|c| c.is_ascii_hexdigit())
                || !ext.bytes().all(|c| c.is_ascii_lowercase())
            {
                return Err(format!("{label} 的版本或文件名无效"));
            }
            let target = format!("docs/books/{id}/assets/{}", asset.file);
            if !self.assets.contains_key(&target) {
                // Single-article tasks may only reference files that an export
                // already packaged. Never extend the task's write boundary.
                let source = if packaged_only {
                    let path = cwd.join(&target);
                    if !path.try_exists().map_err(|e| e.to_string())? {
                        continue;
                    }
                    output_target(cwd, &target)?
                } else {
                    dir.join(&asset.file)
                };
                let data = read(&source, 8 * 1024 * 1024)?;
                if sha256(&data) != digest || !valid(ext, &data) {
                    return Err(format!("资源 {label} 摘要或格式不符"));
                }
                if self.assets.values().map(Vec::len).sum::<usize>() + data.len() > 64 * 1024 * 1024
                {
                    return Err("整书资源超过 64 MiB".into());
                }
                self.assets.insert(target, data);
            }
            let url = format!("../../assets/{}", asset.file);
            if matches!(ext, "txt" | "pdf") {
                let _ = write!(md, "\n[{label}]({url})\n");
                let _ = write!(extra, r#"<p><a href="{url}" download>{label}</a></p>"#);
            } else {
                let _ = write!(md, "\n![{label}]({url})\n");
                let _ = write!(
                    extra,
                    r#"<figure><img src="{url}" alt="{label}" style="max-width:100%;height:auto"><figcaption>{label}</figcaption></figure>"#
                );
            }
        }
        let pos = html.rfind("</main>").ok_or("文章 HTML 缺少正文结束标记")?;
        html.insert_str(pos, &extra);
        Ok(())
    }
}
