//! Check project-root launch instructions against the pinned tree. A present
//! manifest does not prove that dependencies, scripts or binaries work.
use super::*;

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize)]
pub(super) struct Root {
    missing_cargo: bool,
    missing_package: bool,
}

impl Root {
    pub(super) fn pinned(cwd: &Path, revision: &str) -> Option<Self> {
        if revision.len() < 40 || !revision.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let listing = git(
            cwd,
            &[
                "ls-tree",
                "-z",
                revision,
                "--",
                "Cargo.toml",
                "package.json",
            ],
        )
        .ok()?;
        let present = |name: &str| {
            listing.split(|b| *b == 0).any(|row| {
                row.starts_with(b"100")
                    && row.split(|b| *b == b'\t').nth(1) == Some(name.as_bytes())
            })
        };
        Some(Self {
            missing_cargo: !present("Cargo.toml"),
            missing_package: !present("package.json"),
        })
    }

    pub(super) fn conflict(self, text: &str) -> Option<String> {
        if !self.missing_cargo && !self.missing_package {
            return None;
        }
        static COMMAND: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?-u:\b)(cargo[ \t]+run|npm[ \t]+(?:run|start|test))(?-u:\b)")
                .unwrap()
        });
        for sentence in text.split(['。', '！', '？', '；', '\n']) {
            for hit in COMMAND.find_iter(sentence) {
                let cargo = hit.as_str().starts_with("cargo");
                if !(if cargo {
                    self.missing_cargo
                } else {
                    self.missing_package
                }) {
                    continue;
                }
                let before = sentence[..hit.start()].trim_end_matches([' ', '`']);
                let after = &sentence[hit.end()..];
                // Explicit working directories and alternative manifests need
                // their own resolution. Do not treat them as root commands.
                if before.ends_with(['/', '-', '.'])
                    || after.starts_with('-')
                    || before.contains("cd ")
                    || before.contains("子目录")
                    || after.contains("--manifest-path")
                    || after.contains("--prefix")
                    || [
                        "无法",
                        "不能",
                        "不要",
                        "不可",
                        "不支持",
                        "不应",
                        "没有",
                        "缺少",
                        "先创建",
                        "初始化后",
                    ]
                    .iter()
                    .any(|s| before.contains(s))
                    || [
                        "无法",
                        "不可用",
                        "会失败",
                        "会报错",
                        "不能",
                        "需要",
                        "要求",
                        "依赖",
                    ]
                    .iter()
                    .any(|s| after.trim_start_matches([' ', '`']).starts_with(s))
                {
                    continue;
                }
                let instruction = before.is_empty()
                    || [
                        "执行",
                        "运行",
                        "输入",
                        "启动",
                        "使用",
                        "通过",
                        "命令为",
                        "根目录",
                        "：",
                    ]
                    .iter()
                    .any(|s| before.ends_with(s));
                if !instruction {
                    continue;
                }
                let manifest = if cargo { "Cargo.toml" } else { "package.json" };
                return Some(format!(
                    "固定版本的项目根目录缺少 {manifest}，无法据此要求执行 {}。请改用源码中可核对的入口和输入条件",
                    hit.as_str()
                ));
            }
        }
        None
    }

    // Only normalize the common bare launch instruction on new drafts. Never
    // remove arguments, choose a binary, or rewrite an approved experiment.
    fn normalize(self, text: &mut String) {
        if !self.missing_cargo || self.conflict(text).is_none() {
            return;
        }
        static BARE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(
                r"(?:在项目根目录)?(?:执行|运行) *cargo run(?: *启动程序)? *(后|时|[，。？]|$)",
            )
            .unwrap()
        });
        if text.matches("cargo run").count() == 1 && !text.contains("cd ") {
            *text = BARE.replace(text, "运行已编译的程序$1").into_owned();
        }
    }

    pub(super) fn draft(self, article: &mut Article) {
        self.normalize(&mut article.question);
        if let Some(c) = article.coverage.as_mut() {
            self.experiment(c);
        }
    }

    pub(super) fn experiment(self, c: &mut Coverage) {
        if c.case_id.is_none() && c.expected.is_none() {
            self.normalize(&mut c.condition);
        }
        if let Some(other) = c.contrast.as_mut() {
            if other.case_id.is_none() && other.expected.is_none() {
                self.normalize(&mut other.condition);
            }
        }
    }

    pub(super) fn prior(self, a: &Article) -> Option<String> {
        for text in [&a.title, &a.question] {
            if let Some(reason) = self.conflict(text) {
                return Some(reason);
            }
        }
        let c = a.coverage.as_ref()?;
        self.conflict(&c.condition)
            .or_else(|| self.conflict(&c.observe))
            .or_else(|| {
                let other = c.contrast.as_ref()?;
                self.conflict(&other.condition)
                    .or_else(|| self.conflict(&other.observe))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn use_only_manifests_at_the_pinned_root() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        git(cwd, &["init", "-q"]).unwrap();
        std::fs::create_dir(cwd.join("example")).unwrap();
        std::fs::write(cwd.join("example/Cargo.toml"), "[package]").unwrap();
        std::fs::write(cwd.join("package.json"), "{}").unwrap();
        git(cwd, &["add", "."]).unwrap();
        let tree = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        std::fs::remove_file(cwd.join("package.json")).unwrap();
        std::fs::write(cwd.join("Cargo.toml"), "[package]").unwrap();
        let root = Root::pinned(cwd, tree.trim()).unwrap();
        assert!(
            root.conflict("在项目根目录执行 cargo run 启动程序")
                .is_some()
        );
        assert!(root.conflict("npm run test").is_none());
        git(cwd, &["add", "-A"]).unwrap();
        let tree = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        let next = Root::pinned(cwd, tree.trim()).unwrap();
        assert!(next.conflict("执行 cargo run").is_none());
        assert!(next.conflict("执行 npm run build").is_some());
    }

    #[test]
    fn distinguish_instructions_from_alternate_directories_and_diagnostics() {
        let root = Root {
            missing_cargo: true,
            missing_package: true,
        };
        for text in [
            "执行 cargo run 后，输出什么？",
            "在根目录执行 `cargo run`",
            "npm test",
            "运行 npm start",
        ] {
            assert!(root.conflict(text).is_some(), "{text}");
        }
        for text in [
            "cd example && cargo run",
            "执行 cargo run --manifest-path demo/Cargo.toml",
            "不要执行 cargo run",
            "cargo run 需要 Cargo.toml",
            "执行 npm run build --prefix demo",
            "执行 cargo run-script",
            "运行已编译的程序",
        ] {
            assert!(root.conflict(text).is_none(), "{text}");
        }
        let mut question = "执行 cargo run 后，输出什么？".to_string();
        root.normalize(&mut question);
        assert_eq!(question, "运行已编译的程序后，输出什么？");
        let mut condition = "在项目根目录执行 cargo run 启动程序".to_string();
        root.normalize(&mut condition);
        assert_eq!(condition, "运行已编译的程序");
        let mut args = "执行 cargo run -- 42".to_string();
        root.normalize(&mut args);
        assert_eq!(args, "执行 cargo run -- 42");
        assert!(root.conflict(&args).is_some());
    }

    #[test]
    fn old_text_reopens_only_the_unsupported_field() {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        draft.example_input = "在项目根目录执行 cargo run".into();
        m.run_root.missing_cargo = true;
        assert!(
            article_contract::check_submission(&draft, &m)
                .unwrap_err()
                .only_field("example_input")
        );
        m.run_root.missing_cargo = false;
        assert!(article_contract::check_submission(&draft, &m).is_ok());
    }
}
