//! Install one OpenAI credential in each agent account's private Pi store.
use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use axum::extract::{State, rejection::JsonRejection};
use axum::{Json, http::StatusCode, response::Response};
use serde_json::json;
use tokio::io::AsyncWriteExt;

use super::{AppState, fresh};
use crate::executor::{ExecSpec, Executor, Prepared};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    api_key: String,
}

pub(super) async fn login(
    State(state): State<AppState>,
    request: Result<Json<Request>, JsonRejection>,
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
            "Pi login requires the default agent directory",
        ));
    }
    let Ok(guard) = state.pi_login.clone().try_lock_owned() else {
        return fresh((StatusCode::CONFLICT, "Pi login already in progress"));
    };
    let credential = json!({"type":"api_key", "key":key}).to_string();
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
                    let write = install(state.dispatcher.executor(), host, &credential);
                    let success = matches!(
                        tokio::time::timeout(Duration::from_secs(10), write).await,
                        Ok(Ok(()))
                    );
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

async fn install(executor: &Executor, host: &str, credential: &str) -> anyhow::Result<()> {
    let account = executor
        .account(host)
        .filter(|a| a.uid != 0 && a.home.is_absolute())
        .ok_or_else(|| anyhow::anyhow!("Invalid agent account"))?;
    // Pi's own login command requires a TTY. Run a fixed, isolated helper
    // after the executor drops privileges. Only stdin carries the credential.
    let Prepared {
        mut command,
        guard: _guard,
    } = executor.command(&ExecSpec {
        program: "/usr/bin/python3".into(),
        args: vec![
            "-IS".into(),
            "-c".into(),
            include_str!("pi_login.py").into(),
        ],
        host_user: Some(host.into()),
        ..Default::default()
    })?;
    let mut child = command
        .env("HOME", &account.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(credential.as_bytes())
        .await?;
    anyhow::ensure!(child.wait().await?.success(), "Pi credential update failed");
    Ok(())
}
