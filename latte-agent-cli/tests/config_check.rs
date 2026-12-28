//! Run each check in a private home so disabled-model tests cannot modify
//! a developer's settings or pick up an unrelated tier mapping.
use std::{fs, process::Command};

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let workflows = dir.path().join(".latte/workflows.d");
    for path in [
        home.join("models.d"),
        home.join("agents.d"),
        workflows.clone(),
    ] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(
        home.join("models.d/local.toml"),
        r#"
[[models]]
name = "off"
enabled = false
api = "openai"
provider = "local"
base_url = "http://127.0.0.1:1"
api_key = "private-test-value"
context_window = 1000
max_tokens = 256
[[models]]
name = "active"
api = "openai"
provider = "local"
base_url = "http://127.0.0.1:1"
api_key = "private-test-value"
context_window = 1000
max_tokens = 256
"#,
    )
    .unwrap();
    for (role, chain) in [
        ("writer", r#"["off", "active"]"#),
        ("blocked", r#"["off"]"#),
    ] {
        fs::write(
            home.join("agents.d").join(format!("{role}.toml")),
            format!(
                r#"
[roles.{role}]
id = "{role}"
name = "{role}"
category = "verification"
model_tier = "standard"
model_chain = {chain}
"#
            ),
        )
        .unwrap();
    }
    fs::write(
        workflows.join("root.toml"),
        "name = 'root'\n[[steps]]\nid = 'child'\nworkflow = 'child'\n",
    )
    .unwrap();
    fs::write(
        workflows.join("child.toml"),
        "name = 'child'\n[[steps]]\nid = 'write'\nspeakers = ['writer']\ntask = 'write'\n",
    )
    .unwrap();
    dir
}

#[test]
fn piped_exit_commands_do_not_dispatch_a_model_turn() {
    use std::{io::Write, process::Stdio};
    let dir = fixture();
    for cmd in ["/quit", "/exit"] {
        let home = dir.path().join("home");
        let mut child = Command::new(env!("CARGO_BIN_EXE_latte-agent"))
            .current_dir(dir.path())
            .env("LATTE_HOME", &home)
            .env("HOME", &home)
            .args(["chat", "--role", "writer", "--no-session-index"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{cmd}").unwrap();
        let out = child.wait_with_output().unwrap();
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success() && !log.contains("turn request"),
            "{log}"
        );
    }
}

#[test]
fn offline_check_uses_nested_roles_and_only_explicit_enabled_fallbacks() {
    let dir = fixture();
    let home = dir.path().join("home");
    let check = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_latte-agent"))
            .current_dir(dir.path())
            .env("LATTE_HOME", &home)
            .env("HOME", &home)
            .args(["config", "check"])
            .args(args)
            .output()
            .unwrap();
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!log.contains("private-test-value"));
        (out.status.success(), log)
    };
    let (ok, log) = check(&["--workflow", "root", "--role", "writer"]);
    assert!(
        ok && log.contains("writer -> active") && !log.contains("blocked"),
        "{log}"
    );
    let (ok, log) = check(&["--workflow", "root"]);
    assert!(ok && log.contains("writer -> active"), "{log}");
    let (ok, log) = check(&[]);
    assert!(
        !ok && log.contains("blocked.toml") && log.contains("writer -> active"),
        "{log}"
    );
    assert!(!check(&["--role", "unknown"]).0);
    assert!(!check(&["--workflow", "unknown"]).0);
}
