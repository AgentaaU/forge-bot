//! Apply Pi administration changes once per agent Linux account.
use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use axum::extract::{State, rejection::JsonRejection};
use axum::{Json, http::StatusCode, response::Response};
use serde_json::json;
use tokio::io::AsyncWriteExt;

use super::{AppState, fresh, pi_registered};
use crate::executor::{ExecSpec, Prepared};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LoginRequest {
    api_key: String,
}

pub(super) async fn login(
    State(state): State<AppState>,
    request: Result<Json<LoginRequest>, JsonRejection>,
) -> Response {
    // Never return extractor diagnostics (they can contain request data).
    let Ok(Json(request)) = request else {
        return fresh((StatusCode::BAD_REQUEST, "Expected a JSON API key"));
    };
    let key = request.api_key.trim();
    // Pi also interprets keys as environment names or !commands. Only store
    // literal OpenAI keys, even on deployments with operator auth disabled.
    if !key.starts_with("sk-")
        || !(4..=512).contains(&key.len())
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return fresh((StatusCode::BAD_REQUEST, "Invalid OpenAI API key"));
    }
    let credential = json!({"type":"api_key", "key":key}).to_string();
    apply(state, Change::Login(credential)).await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InstallRequest {
    source: String,
}

pub(super) const AUTH_REQUIRED: &str = "To install or update extensions, enable auth and configure an Admin token, then restart forge-bot.";

pub(super) async fn install(
    State(state): State<AppState>,
    request: Result<Json<InstallRequest>, JsonRejection>,
) -> Response {
    // Packages can execute code as every agent. Never expose installation
    // to anonymous callers, even on gateways that allow public Admin access.
    if !state.config.auth {
        return fresh((StatusCode::FORBIDDEN, AUTH_REQUIRED));
    }
    let Ok(Json(request)) = request else {
        return fresh((StatusCode::BAD_REQUEST, "Expected a JSON package source"));
    };
    let source = request.source.trim();
    if !valid_source(source) {
        return fresh((
            StatusCode::BAD_REQUEST,
            "Enter an npm: package or an HTTPS Git repository.",
        ));
    }
    apply(state, Change::Install(source.to_owned())).await
}

// Allow named registry packages and HTTPS Git repositories, with an optional
// version or ref. Exclude local paths, credentials and package-manager flags.
fn valid_source(source: &str) -> bool {
    fn name(part: &str) -> bool {
        part.starts_with(|c: char| c.is_ascii_alphanumeric())
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    }
    if source.len() > 512 {
        return false;
    }
    if let Some(package) = source.strip_prefix("npm:") {
        // npm-package-arg treats an archive suffix on a bare spec or on
        // its version as a local file, resolved relative to the agent home.
        let lower = package.to_ascii_lowercase();
        if [".tgz", ".tar.gz", ".tar"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
        {
            return false;
        }
        let package = if let Some(scoped) = package.strip_prefix('@') {
            let Some((scope, package)) = scoped.split_once('/') else {
                return false;
            };
            if !name(scope) {
                return false;
            }
            package
        } else {
            package
        };
        return match package.split_once('@') {
            Some((package, version)) => name(package) && name(version),
            None => name(package),
        };
    }
    let Some(repo) = source
        .strip_prefix("git:")
        .or_else(|| source.strip_prefix("https://"))
    else {
        return false;
    };
    let Some((host, path)) = repo.split_once('/') else {
        return false;
    };
    let (path, reference) = path
        .split_once('@')
        .map_or((path, None), |(path, r)| (path, Some(r)));
    host.contains('.')
        && host.split('.').all(name)
        && path.contains('/')
        && path.split('/').all(name)
        && reference.is_none_or(|r| r.split('/').all(name))
}

// Pi skips exact npm versions during update, even if the installed files
// are missing or belong to another version. Tags and Git refs still update.
fn exact_npm_pin(source: &str) -> bool {
    source
        .strip_prefix("npm:")
        .and_then(|spec| spec.trim_start_matches('@').split_once('@'))
        .is_some_and(|(_, version)| {
            semver::Version::parse(version.strip_prefix('v').unwrap_or(version)).is_ok()
        })
}

enum Change {
    Login(String),
    Install(String),
}

async fn apply(state: AppState, change: Change) -> Response {
    let pi = &state.config.pi_rpc;
    if pi.env.contains_key("PI_CODING_AGENT_DIR")
        || pi.env.contains_key("HOME")
        || pi
            .args
            .iter()
            .any(|arg| arg == "--agent-dir" || arg.starts_with("--agent-dir="))
    {
        return fresh((
            StatusCode::CONFLICT,
            "Pi administration requires the default agent directory",
        ));
    }
    let Ok(guard) = state.pi_admin.clone().try_lock_owned() else {
        return fresh((
            StatusCode::CONFLICT,
            "Another Pi change is in progress. Try again later.",
        ));
    };
    let timeout = Duration::from_secs(match change {
        Change::Login(_) => 10,
        Change::Install(_) => 120,
    });
    // Finish the batch even if the operator navigates away.
    tokio::spawn(async move {
        let _guard = guard;
        let mut accounts = BTreeMap::new();
        let mut updated = Vec::new();
        let mut failed = Vec::new();
        for user in state
            .dispatcher
            .identities()
            .users()
            .iter()
            .filter(|u| u.is_agent())
        {
            let host = user.host_user.as_str();
            let success = match accounts.get(host) {
                Some(&success) => success,
                None => {
                    let write = apply_to_account(&state, host, &change);
                    let success = matches!(tokio::time::timeout(timeout, write).await, Ok(Ok(())));
                    accounts.insert(host, success);
                    success
                }
            };
            if success {
                updated.push(&user.id);
            } else {
                failed.push(&user.id);
            }
        }
        if !updated.is_empty() {
            state
                .model_catalogs
                .lock()
                .expect("model catalog mutex poisoned")
                .retain(|(_, agent), _| agent != "pi-rpc");
        }
        let status = if failed.is_empty() {
            StatusCode::OK
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        fresh((status, Json(json!({"updated":updated, "failed":failed}))))
    })
    .await
    .unwrap_or_else(|_| fresh(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn apply_to_account(state: &AppState, host: &str, change: &Change) -> anyhow::Result<()> {
    let executor = state.dispatcher.executor();
    let account = executor
        .account(host)
        .filter(|a| a.uid != 0 && a.home.is_absolute())
        .ok_or_else(|| anyhow::anyhow!("Invalid agent account"))?;
    let prepare = |mut spec: ExecSpec| -> anyhow::Result<Prepared> {
        spec.host_user = Some(host.into());
        let mut prepared = executor.command(&spec)?;
        prepared
            .command
            .env("HOME", &account.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Ok(prepared)
    };
    match change {
        // Pi's own login command requires a TTY. Only stdin carries the credential.
        Change::Login(credential) => {
            let mut helper = prepare(ExecSpec {
                program: "/usr/bin/python3".into(),
                args: vec![
                    "-IS".into(),
                    "-c".into(),
                    include_str!("pi_login.py").into(),
                ],
                ..Default::default()
            })?;
            let mut child = helper.command.stdin(Stdio::piped()).spawn()?;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(credential.as_bytes())
                .await?;
            anyhow::ensure!(child.wait().await?.success(), "Pi login failed");
        }
        Change::Install(source) => {
            let registered = async || -> anyhow::Result<bool> {
                let mut check = prepare(ExecSpec {
                    program: state.forge_bot_exe.into(),
                    args: vec!["pi-registered".into(), source.clone()],
                    ..Default::default()
                })?;
                match check.command.status().await?.code() {
                    Some(0) => Ok(true),
                    Some(code) if code == i32::from(pi_registered::ABSENT) => Ok(false),
                    _ => anyhow::bail!("Cannot read Pi package registrations"),
                }
            };
            let pi = &state.config.pi_rpc;
            let present = registered().await?;
            // Pi returns success when offline mode skips an update.
            if present
                && pi.env.get("PI_OFFLINE").is_some_and(|v| {
                    v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
                })
            {
                anyhow::bail!("Pi updates disabled in offline mode");
            }
            // Update retains the registered pin. Install changed sources
            // and reconcile exact npm pins against the files on disk.
            let action = if present && !exact_npm_pin(source) {
                "update"
            } else {
                "install"
            };
            let mut installer = prepare(ExecSpec {
                program: pi.command.clone(),
                args: vec![action.into(), source.clone()],
                env: pi.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                cwd: Some(account.home.clone()),
                ..Default::default()
            })?;
            let status = installer
                .command
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .await?;
            anyhow::ensure!(status.success(), "Pi {action} failed");

            // Pi can exit successfully even when it fails to save settings.
            // Check as the same account, within the original install timeout.
            anyhow::ensure!(registered().await?, "Pi package registration not confirmed");
        }
    }
    Ok(())
}
