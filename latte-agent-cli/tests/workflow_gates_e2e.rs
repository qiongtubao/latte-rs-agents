mod common;

use std::process::Stdio;
use std::time::Duration;

#[tokio::test]
async fn cli_step_workflow_blocks_downstream_on_rejected_verdict() {
    let (server, url) =
        common::start_model_mock("旧裁决曾是 GATE: PASS，当前仍有阻断问题。\nGATE: REWORK").await;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        dir.path().join("models.toml"),
        format!(
            r#"
[[models.models]]
name = "e2e-stub"
api = "openai"
provider = "e2e"
base_url = "{url}"
api_key = "test-key"
context_window = 32000
max_tokens = 4096
"#
        ),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("agents.toml"),
        r#"
[advisor]
enabled = false
[roles.worker]
id = "worker"
name = "Worker"
category = "execution"
model_tier = "standard"
model_chain = ["e2e-stub"]
"#,
    )
    .unwrap();
    let definitions = dir.path().join("definitions");
    std::fs::create_dir(&definitions).unwrap();
    std::fs::write(
        definitions.join("fixture.toml"),
        r#"
name = "fixture"
max_rounds = 1
[[steps]]
id = "implement"
speakers = ["worker"]
prompt = "implement-fixture"
[[steps]]
id = "review"
speakers = ["worker"]
prompt = "review-fixture"
loop_until = "GATE: PASS"
loop_verdict_values = ["PASS", "REWORK"]
loop_back_to = "implement"
loop_no_release_on = "GATE: REWORK"
max_iterations = 2
[[steps]]
id = "publish"
speakers = ["worker"]
prompt = "publish-fixture"
"#,
    )
    .unwrap();

    let output = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_latte-agent"))
            .current_dir(dir.path())
            .env("LATTE_HOME", &home)
            .args([
                "workflow",
                "--workflow",
                "fixture",
                "--topic",
                "test gate behavior",
                "--discussion-config",
                "definitions",
                "--agents-config",
                "agents.toml",
                "--models-config",
                "models.toml",
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("CLI must terminate on gate exhaustion")
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("跳过 advisor 复核"), "{stderr}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Workflow Complete"));
    let requests = server.received_requests().await.unwrap();
    let calls = |prompt: &str| {
        requests
            .iter()
            .filter(|req| String::from_utf8_lossy(&req.body).contains(prompt))
            .count()
    };
    assert_eq!(calls("implement-fixture"), 2);
    assert_eq!(calls("review-fixture"), 2);
    assert_eq!(calls("publish-fixture"), 0);
}
