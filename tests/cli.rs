//! End-to-end checks of the `forge-bot` binary's CLI.
//!
//! These exercise `src/main.rs` (which unit tests cannot reach) and the
//! startup validation an operator sees before the service runs.

use std::process::Command;

#[tokio::test]
async fn pi_registration_reports_only_status_and_bounds_settings_reads() {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".pi/agent");
    let path = agent.join("settings.json");
    let check = async |expected| {
        let run = tokio::process::Command::new(env!("CARGO_BIN_EXE_forge-bot"))
            .args(["pi-registered", "npm:tools"])
            .env("PATH", "")
            .env("FORGE_BOT_CONFIG", home.path().join("missing.toml"))
            .env("HOME", home.path())
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("settings check blocked")
            .unwrap();
        assert_eq!(output.status.code(), Some(expected));
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
    };
    check(3).await;
    std::fs::create_dir_all(&agent).unwrap();
    for (contents, status) in [
        ("{}", 3),
        (r#"{"packages":["npm:tools@1"]}"#, 3),
        (r#"{"packages":[{"source":"npm:tools","skills":[]}]}"#, 0),
        ("[]", 1),
        (r#"{"packages":null}"#, 1),
        (r#"{"packages":["npm:tools",null]}"#, 1),
        (r#"{"packages":[{},{"source":"npm:tools"}]}"#, 1),
        (r#"{"packages":[{"source":42}]}"#, 1),
        (r#"{"packages":["npm:tools"],"other":NaN}"#, 1),
    ] {
        write(&path, contents);
        check(status).await;
    }
    let mut settings = b"\xef\xbb\xbf{\"packages\":[\"npm:tools\"]}".to_vec();
    settings.resize(1024 * 1024, b' ');
    std::fs::write(&path, &settings).unwrap();
    check(0).await;
    settings.push(b' ');
    std::fs::write(&path, settings).unwrap();
    check(1).await;
    std::fs::remove_file(&path).unwrap();
    rustix::fs::mkfifoat(rustix::fs::CWD, &path, rustix::fs::Mode::RUSR).unwrap();
    check(1).await;
}

#[test]
fn version_reports_the_build_commit_without_config_or_runtime_git() {
    let dir = tempfile::tempdir().unwrap();
    for flag in ["--version", "-V"] {
        let output = Command::new(env!("CARGO_BIN_EXE_forge-bot"))
            .arg(flag)
            .current_dir(dir.path())
            .env("PATH", "")
            .env("FORGE_BOT_CONFIG", dir.path().join("missing.toml"))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "forge-bot {} ({})\n",
                env!("CARGO_PKG_VERSION"),
                env!("FORGE_BOT_COMMIT")
            )
        );
    }
}

fn write(path: &std::path::Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
}

fn check(config: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_forge-bot"))
        .arg("--config")
        .arg(config)
        .arg("check")
        .output()
        .expect("the forge-bot binary should run")
}

#[test]
fn check_accepts_a_configured_user() {
    let dir = tempfile::tempdir().unwrap();
    let passwd = dir.path().join("passwd");
    write(
        &passwd,
        &format!(
            "agent:x:1000:1000::{}:/bin/bash\n",
            dir.path().join("home/agent").display()
        ),
    );
    // A real cgroup root exposes the cgroup interface files.
    let cgroup_root = dir.path().join("cgroup");
    std::fs::create_dir_all(&cgroup_root).unwrap();
    write(&cgroup_root.join("cgroup.controllers"), "");
    let config = dir.path().join("forge-bot.toml");
    write(
        &config,
        &format!(
            r#"
[forgejo]
base_url = "http://forge.example.com"
bot_username = "forge-bot"

[policy]
allow_all = true

[workspace]
enabled = false

[executor]
cgroup_root = "{}"
passwd_file = "{}"

[users.forge-bot]
role = "default"
host_user = "agent"
token = "secret"
"#,
            cgroup_root.display(),
            passwd.display()
        ),
    );

    let output = check(&config);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("default agent:"));
    assert!(stdout.contains("users:         forge-bot=agent"));
    assert!(stdout.contains("automatic fallback: enabled"));

    let base = std::fs::read_to_string(&config).unwrap();
    write(&config, &format!("{base}\n[capacity]\nfallback = false\n"));
    let output = check(&config);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("automatic fallback: disabled"));
}

#[test]
fn check_rejects_an_unknown_host_user() {
    let dir = tempfile::tempdir().unwrap();
    let passwd = dir.path().join("passwd");
    write(
        &passwd,
        &format!(
            "agent:x:1000:1000::{}:/bin/bash\n",
            dir.path().join("home/agent").display()
        ),
    );
    let config = dir.path().join("forge-bot.toml");
    write(
        &config,
        &format!(
            r#"
[forgejo]
base_url = "http://forge.example.com"
bot_username = "forge-bot"

[policy]
allow_all = true

[workspace]
enabled = false

[executor]
cgroup_root = "{}"
passwd_file = "{}"

[users.forge-bot]
role = "default"
host_user = "ghost"
"#,
            dir.path().join("cgroup").display(),
            passwd.display()
        ),
    );

    let output = check(&config);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unknown Linux account"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn check_accepts_a_human_without_a_linux_account() {
    let dir = tempfile::tempdir().unwrap();
    let passwd = dir.path().join("passwd");
    write(
        &passwd,
        &format!(
            "agent:x:1000:1000::{}:/bin/bash\n",
            dir.path().join("home/agent").display()
        ),
    );
    let cgroup_root = dir.path().join("cgroup");
    std::fs::create_dir_all(&cgroup_root).unwrap();
    write(&cgroup_root.join("cgroup.controllers"), "");
    let config = dir.path().join("forge-bot.toml");
    write(
        &config,
        &format!(
            r#"
[forgejo]
base_url = "http://forge.example.com"
bot_username = "forge-bot"

[policy]
allow_all = true

[workspace]
enabled = false

[executor]
cgroup_root = "{}"
passwd_file = "{}"

[users.forge-bot]
role = "default"
host_user = "agent"

[users.alice]
role = "human"
"#,
            cgroup_root.display(),
            passwd.display()
        ),
    );

    let output = check(&config);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("alice="), "{stdout}");
}

#[test]
fn load_json_works_without_config_or_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_forge-bot"))
        .env_clear()
        .current_dir(dir.path())
        .envs(std::env::vars_os().filter(|(k, _)| k == "LLVM_PROFILE_FILE"))
        .env("FORGE_BOT_CONFIG", dir.path().join("missing.toml"))
        .args(["load", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(matches!(
        report["decision"].as_str(),
        Some("hold" | "dispatch")
    ));
    assert_eq!(report["retry_seconds"], 15);
    assert_eq!(report["limits"]["cpu_busy_max"], 90.);
    assert_eq!(report["readings"].as_object().unwrap().len(), 3);
    assert!(report["reasons"].is_array() && report["warnings"].is_array());
}
