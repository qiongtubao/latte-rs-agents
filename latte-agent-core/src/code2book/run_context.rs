//! Check project-root launch instructions against the pinned tree. A present
//! manifest does not prove that dependencies, scripts or binaries work.
use super::*;

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Root {
    missing_cargo: bool,
    missing_package: bool,
    // None means unknown. Only a complete inventory can disprove a command.
    scripts: Option<BTreeSet<String>>,
    binaries: Option<BTreeSet<String>>,
    default_run: Option<String>,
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
                "server.js",
                "src/main.rs",
                "src/bin",
                "Cargo.toml",
                "package.json",
            ],
        )
        .ok()?;
        let present = |name: &str| {
            listing.split(|b| *b == 0).any(|row| {
                (row.starts_with(b"100") || row.starts_with(b"120000"))
                    && row.split(|b| *b == b'\t').nth(1) == Some(name.as_bytes())
            })
        };
        let read = |name: &str| {
            present(name)
                .then(|| pinned_source_text(cwd, revision, name, 256 * 1024).ok())
                .flatten()
        };
        let mut root = Self {
            missing_cargo: !present("Cargo.toml"),
            missing_package: !present("package.json"),
            ..Self::default()
        };
        if let Some(json) = read("package.json")
            .and_then(|raw| serde_json::from_str::<serde_json::Map<String, Value>>(&raw).ok())
        {
            let mut names = BTreeSet::new();
            if let Some(scripts) = json.get("scripts").and_then(Value::as_object) {
                names.extend(scripts.keys().cloned());
            }
            if present("server.js") {
                names.insert("start".into());
            }
            // Keep validation metadata bounded even for generated manifests.
            if names.iter().map(String::len).sum::<usize>() + names.len() * 3 <= 4096 {
                root.scripts = Some(names);
            }
        }
        if let Some(manifest) = read("Cargo.toml").and_then(|raw| raw.parse::<toml::Table>().ok()) {
            let has_bin_dir = listing
                .split(|b| *b == 0)
                .any(|row| row.ends_with(b"\tsrc/bin"));
            root.index_package(&manifest, present("src/main.rs"), has_bin_dir);
        }
        Some(root)
    }

    fn index_package(&mut self, manifest: &toml::Table, main: bool, bin_dir: bool) {
        if manifest
            .get("workspace")
            .and_then(|w| w.get("default-members"))
            .is_some()
        {
            return;
        }
        let Some(package) = manifest.get("package").and_then(toml::Value::as_table) else {
            return; // A virtual workspace may select binaries from its members.
        };
        let Some(name) = package.get("name").and_then(toml::Value::as_str) else {
            return;
        };
        let mut names = BTreeSet::new();
        if let Some(bins) = manifest.get("bin").and_then(toml::Value::as_array) {
            for target in bins {
                let Some(bin) = target.get("name").and_then(toml::Value::as_str) else {
                    return;
                };
                names.insert(bin.to_owned());
            }
        }
        if package.get("autobins").and_then(toml::Value::as_bool) != Some(false) {
            // Avoid guessing Cargo discovery rules for nested targets, custom
            // paths, or older editions with explicit [[bin]] declarations.
            if bin_dir || (main && !names.is_empty()) {
                return;
            }
            if main {
                names.insert(name.to_owned());
            }
        }
        if names.iter().map(String::len).sum::<usize>() + names.len() * 3 > 4096 {
            return;
        }
        self.default_run = package
            .get("default-run")
            .and_then(toml::Value::as_str)
            .map(str::to_owned);
        self.binaries = Some(names);
    }

    fn target_error(&self, command: &str, after: &str) -> Option<String> {
        let args = after
            .split(['`', '，', '。', '；', '？', '|', '&', ';'])
            .next()?
            .trim();
        if command.starts_with("cargo") {
            let bins = self.binaries.as_ref()?;
            if let Some(target) = args
                .strip_prefix("--bin ")
                .or_else(|| args.strip_prefix("--bin="))
            {
                let name = target.split_whitespace().next()?;
                if !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
                    || target
                        .split_whitespace()
                        .nth(1)
                        .is_some_and(|arg| arg != "--")
                {
                    return None;
                }
                return (!bins.contains(name)).then(|| {
                    format!(
                        "固定版本的根包没有名为 {name} 的二进制目标，请核对 cargo run --bin 参数"
                    )
                });
            }
            if !args.is_empty() && args != "--" && !args.starts_with("-- ") {
                return None; // flags may select another package, example or target
            }
            if bins.is_empty() {
                return Some("固定版本根包没有二进制目标，无法直接执行 cargo run".into());
            }
            if let Some(default) = &self.default_run {
                if !bins.contains(default) {
                    return Some(
                        "固定版本 Cargo.toml 的 default-run 未指向已声明的二进制目标".into(),
                    );
                }
            } else if bins.len() > 1 {
                return Some("固定版本根包有多个二进制目标且未设置 default-run，执行 cargo run 需要明确选择 --bin".into());
            }
            return None;
        }
        let scripts = self.scripts.as_ref()?;
        if args
            .split_whitespace()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg.starts_with('-'))
        {
            return None; // includes workspace selectors and --if-present
        }
        let verb = command.split_whitespace().nth(1)?;
        let script = if verb == "run" {
            args.split_whitespace().next()?
        } else {
            verb
        };
        if matches!(script, "env" | "restart")
            || scripts.contains(script)
            || !script
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.:".contains(&c))
        {
            return None;
        }
        Some(format!(
            "固定版本的根目录 package.json 未提供可执行的 npm 脚本 {script}，请核对入口"
        ))
    }

    pub(super) fn conflict(&self, text: &str) -> Option<String> {
        if !self.missing_cargo
            && !self.missing_package
            && self.scripts.is_none()
            && self.binaries.is_none()
        {
            return None;
        }
        static COMMAND: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?-u:\b)(cargo[ \t]+run|npm[ \t]+(?:run|start|test))(?-u:\b)")
                .unwrap()
        });
        for sentence in text.split(['。', '！', '？', '；', '\n']) {
            for hit in COMMAND.find_iter(sentence) {
                let cargo = hit.as_str().starts_with("cargo");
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
                let missing = if cargo {
                    self.missing_cargo
                } else {
                    self.missing_package
                };
                if !missing {
                    if let Some(error) = self.target_error(hit.as_str(), after) {
                        return Some(error);
                    }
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
    fn normalize(&self, text: &mut String) {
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

    pub(super) fn draft(&self, article: &mut Article) {
        self.normalize(&mut article.question);
        if let Some(c) = article.coverage.as_mut() {
            self.experiment(c);
        }
    }

    pub(super) fn experiment(&self, c: &mut Coverage) {
        if c.case_id.is_none() && c.expected.is_none() {
            self.normalize(&mut c.condition);
        }
        if let Some(other) = c.contrast.as_mut() {
            if other.case_id.is_none() && other.expected.is_none() {
                self.normalize(&mut other.condition);
            }
        }
    }

    pub(super) fn prior(&self, a: &Article) -> Option<String> {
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

    fn snapshot(cwd: &Path) -> Root {
        git(cwd, &["add", "-A"]).unwrap();
        let tree = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        Root::pinned(cwd, tree.trim()).unwrap()
    }

    #[test]
    fn pinned_scripts_respect_defaults_selectors_and_case() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        git(cwd, &["init", "-q"]).unwrap();
        std::fs::write(
            cwd.join("package.json"),
            r#"{"scripts":{"build:web":"echo ok"}}"#,
        )
        .unwrap();
        let root = snapshot(cwd);
        std::fs::write(cwd.join("server.js"), "").unwrap();
        for command in [
            "npm start",
            "执行 `npm run build:Web`",
            "运行 npm test",
            "npm run dev",
        ] {
            assert!(root.conflict(command).is_some(), "{command}");
        }
        for command in [
            "npm run",
            "执行 `npm run build:web`",
            "npm run env",
            "npm run dev -w demo",
            "npm run dev --if-present",
            "npm run build:web -- --watch",
            "npm run $TASK",
        ] {
            assert!(root.conflict(command).is_none(), "{command}");
        }
        assert!(snapshot(cwd).conflict("npm start").is_none());
        let restored: Root = serde_json::from_value(json!(root)).unwrap();
        assert!(restored.conflict("执行 npm run dev").is_some());
    }

    #[test]
    fn cargo_checks_only_resolved_root_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        git(cwd, &["init", "-q"]).unwrap();
        let manifest = cwd.join("Cargo.toml");
        let package = "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n";
        std::fs::write(&manifest, package).unwrap();
        std::fs::create_dir(cwd.join("src")).unwrap();
        std::fs::write(cwd.join("src/lib.rs"), "").unwrap();
        let library = snapshot(cwd);
        assert!(library.conflict("执行 `cargo run`").is_some());
        assert!(library.conflict("cargo run --example demo").is_none());
        assert!(library.conflict("cargo run -p child").is_none());
        std::fs::write(cwd.join("src/main.rs"), "fn main() {}").unwrap();
        assert!(snapshot(cwd).conflict("cargo run").is_none());
        let bins = "autobins=false\n[[bin]]\nname='a'\npath='a.rs'\n[[bin]]\nname='b'\npath='b.rs'";
        std::fs::write(&manifest, format!("{package}{bins}")).unwrap();
        let multiple = snapshot(cwd);
        assert!(multiple.conflict("cargo run -- 42").is_some());
        assert!(multiple.conflict("cargo run --bin b").is_none());
        assert!(multiple.conflict("cargo run --bin=missing -- 42").is_some());
        assert!(multiple
            .conflict("cargo run --bin missing -p child")
            .is_none());
        std::fs::write(&manifest, format!("{package}default-run='b'\n{bins}")).unwrap();
        assert!(snapshot(cwd).conflict("cargo run").is_none());
        std::fs::write(&manifest, "[workspace]\nmembers=['child']").unwrap();
        assert!(snapshot(cwd).conflict("cargo run").is_none());
        std::fs::write(&manifest, package).unwrap();
        std::fs::remove_file(cwd.join("src/main.rs")).unwrap();
        std::fs::create_dir(cwd.join("src/bin")).unwrap();
        std::fs::write(cwd.join("src/bin/demo.rs"), "fn main() {}").unwrap();
        assert!(snapshot(cwd).conflict("cargo run").is_none());
    }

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
        assert!(root
            .conflict("在项目根目录执行 cargo run 启动程序")
            .is_some());
        assert!(root.conflict("npm run test").is_some());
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
            ..Root::default()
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
        assert!(article_contract::check_submission(&draft, &m)
            .unwrap_err()
            .only_field("example_input"));
        m.run_root.missing_cargo = false;
        assert!(article_contract::check_submission(&draft, &m).is_ok());
    }
}
