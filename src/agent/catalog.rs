//! Read-only model discovery using the agents' own catalogs, under the user's
//! Linux account. No prompt, turn, or model override is sent.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use super::pi_rpc::{LaunchSettings, PiRpcClient, persistent_model};
use super::wire::WireProcess;
use crate::config::Config;
use crate::error::{BotError, Result};
use crate::executor::{ExecSpec, Executor};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelCatalog {
    pub models: Vec<String>,
    pub reasoning_efforts: BTreeMap<String, Vec<String>>,
}

fn malformed(agent: &str) -> BotError {
    BotError::Agent {
        name: agent.into(),
        reason: "invalid model catalog response".into(),
    }
}

// Only expose level names, never provider-specific mapped values or CLI flags.
fn pi_level_name(level: &str) -> bool {
    level.len() <= 64
        && level.starts_with(|c: char| c.is_ascii_alphanumeric())
        && level
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn pi_model_levels(model: &Value) -> Option<Vec<String>> {
    if model["reasoning"] == false {
        return Some(vec!["off".into()]);
    }
    let map = model["thinkingLevelMap"].as_object();
    if map.is_none() && model["reasoning"] != true {
        return None; // Older catalogs may provide only a model ID.
    }
    // Pi uses provider defaults through high, null disables a level, and
    // higher levels must be explicitly mapped. Keys are Pi's CLI names.
    let mut levels = Vec::new();
    const IMPLICIT: &[&str] = &["off", "minimal", "low", "medium", "high"];
    for &name in IMPLICIT {
        if model["reasoning"] == true && map.is_none_or(|map| !map.contains_key(name)) {
            levels.push(name.to_owned());
        }
    }
    if let Some(map) = map {
        for (name, value) in map {
            if value.is_string() && pi_level_name(name) {
                levels.push(name.clone());
            }
        }
    }
    levels.sort_by_key(|level| {
        IMPLICIT
            .iter()
            .copied()
            .chain(["xhigh"])
            .position(|name| name == level)
            .unwrap_or(usize::MAX)
    });
    Some(levels)
}

fn add_persistent(levels: &mut Vec<String>) {
    if !levels.iter().any(|level| level == "persistent") {
        levels.push("persistent".into());
    }
}

pub(crate) fn pi_models(data: &Value, persistent: bool) -> Result<ModelCatalog> {
    let mut catalog = ModelCatalog::default();
    for model in data["models"].as_array().ok_or_else(|| malformed("pi"))? {
        let provider = model["provider"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| malformed("pi"))?;
        let id = model["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| malformed("pi"))?;
        let name = format!("{provider}/{id}");
        if let Some(mut levels) = pi_model_levels(model) {
            if persistent && persistent_model(model) {
                add_persistent(&mut levels);
            }
            catalog.reasoning_efforts.insert(name.clone(), levels);
        }
        catalog.models.push(name);
    }
    Ok(catalog)
}

// Explicitly kill even when a query future is cancelled: WireProcess's reader
// and writer tasks otherwise keep running until the process exits.
struct QueryProcess(std::sync::Arc<WireProcess>);
impl Drop for QueryProcess {
    fn drop(&mut self) {
        self.0.kill();
    }
}

/// Use the same provider and catalog overrides for discovery and live runs.
pub(crate) fn codex_app_server_args(args: &[String]) -> Option<Vec<String>> {
    let mut discovery = vec!["app-server".into(), "--listen".into(), "stdio://".into()];
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let config = if matches!(arg, "-c" | "--config") {
            index += 1;
            Some(args.get(index)?.as_str())
        } else {
            arg.strip_prefix("--config=")
                .or_else(|| arg.strip_prefix("-c"))
                .map(|value| value.strip_prefix('=').unwrap_or(value))
        };
        let config = config?;
        let key = config.split_once('=')?.0.trim();
        if !matches!(key, "model_provider" | "model_catalog_json")
            && !key.starts_with("model_providers.")
        {
            return None;
        }
        discovery.extend(["-c".into(), config.into()]);
        index += 1;
    }
    Some(discovery)
}

/// `None` means the adapter has no model discovery protocol. Errors leave the
/// admin page's saved/configured choices usable and are never cooldown events.
pub async fn available_models(
    config: &Config,
    agent: &str,
    executor: &Executor,
    host_user: &str,
) -> Result<Option<ModelCatalog>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let home = executor
        .account(host_user)
        .map(|account| account.home.clone());
    let query = async {
        match agent {
            "codex" => {
                let cfg = config
                    .agents
                    .overrides
                    .get("codex")
                    .cloned()
                    .unwrap_or_default();
                let Some(args) = codex_app_server_args(cfg.args.as_deref().unwrap_or_default())
                else {
                    return Ok(None);
                };
                let spec = ExecSpec {
                    program: cfg.command.unwrap_or_else(|| "codex".into()),
                    args,
                    env: cfg.env.into_iter().collect(),
                    host_user: Some(host_user.into()),
                    cwd: home.clone(),
                };
                let process = QueryProcess(WireProcess::spawn("codex", false, &spec, executor)?);
                process
                    .0
                    .request(
                        "initialize",
                        json!({"clientInfo": {
                            "name": "forge-bot", "version": env!("CARGO_PKG_VERSION")
                        }}),
                        Some(deadline),
                    )
                    .await?;
                let mut catalog = ModelCatalog::default();
                let mut cursor = None;
                for _ in 0..100 {
                    let page = process
                        .0
                        .request(
                            "model/list",
                            json!({
                                "cursor": cursor, "includeHidden": false
                            }),
                            Some(deadline),
                        )
                        .await?;
                    for model in page["data"].as_array().ok_or_else(|| malformed("codex"))? {
                        let id = model["model"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| malformed("codex"))?;
                        catalog.models.push(id.to_owned());
                        if let Some(efforts) = model["supportedReasoningEfforts"].as_array() {
                            catalog.reasoning_efforts.insert(
                                id.to_owned(),
                                super::CODEX_EFFORT_LEVELS
                                    .iter()
                                    .copied()
                                    .filter(|level| {
                                        efforts
                                            .iter()
                                            .any(|option| option["reasoningEffort"] == *level)
                                    })
                                    .map(str::to_owned)
                                    .collect(),
                            );
                        }
                    }
                    match page["nextCursor"].as_str().filter(|s| !s.is_empty()) {
                        Some(next) if cursor.as_deref() != Some(next) => {
                            cursor = Some(next.to_owned())
                        }
                        None => return Ok(Some(catalog)),
                        _ => return Err(malformed("codex")),
                    }
                }
                Err(malformed("codex"))
            }
            "pi-rpc" => {
                let mut cfg = config.pi_rpc.clone();
                cfg.no_session = true;
                let mut client = PiRpcClient::spawn(
                    &cfg,
                    home.as_deref().unwrap_or_else(|| Path::new("")),
                    &[],
                    None,
                    executor,
                    Some(host_user),
                    LaunchSettings::default(),
                )?;
                let data = client.model_data().await?;
                // pi-extension-persistent augments the picker, not the native
                // levels RPC. Discovery must never execute its slash command.
                let persistent = data["models"]
                    .as_array()
                    .is_some_and(|models| models.iter().any(persistent_model))
                    && client.has_persistent_extension().await;
                let mut catalog = pi_models(&data, persistent)?;
                // This RPC only describes the active model. Never switch models
                // to probe other entries or use these levels for the whole list.
                if let Ok(mut levels) = client.available_thinking_levels().await {
                    levels.retain(|level| pi_level_name(level));
                    if let Ok(state) = client.session_state().await
                        && let Some(model) = state.model
                    {
                        if persistent && state.persistent_model {
                            add_persistent(&mut levels);
                        }
                        catalog.reasoning_efforts.insert(model, levels.clone());
                    }
                    catalog.reasoning_efforts.insert(String::new(), levels);
                }
                Ok(Some(catalog))
            }
            _ => Ok(None),
        }
    };
    tokio::time::timeout_at(deadline, query)
        .await
        .map_err(|_| BotError::Agent {
            name: agent.into(),
            reason: "model discovery timed out".into(),
        })?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> String {
        format!(
            "{}/tests/fixtures/fake_model_catalog.py",
            env!("CARGO_MANIFEST_DIR")
        )
    }

    #[tokio::test]
    async fn queries_agent_catalogs_without_starting_a_turn_or_selecting_a_model() {
        let mut config = Config::default();
        config.agents.overrides.insert(
            "codex".into(),
            crate::config::AgentConfig {
                command: Some(fixture()),
                ..Default::default()
            },
        );
        config.pi_rpc.command = fixture();
        let executor = Executor::direct();
        assert_eq!(
            available_models(&config, "codex", &executor, "agent")
                .await
                .unwrap(),
            Some(ModelCatalog {
                models: vec!["first".into(), "second".into()],
                reasoning_efforts: [("first".into(), vec!["max".into(), "ultra".into()])].into(),
            })
        );
        assert_eq!(
            available_models(&config, "pi-rpc", &executor, "agent")
                .await
                .unwrap()
                .unwrap()
                .models,
            ["test/pi-model", "openai-codex/gpt-6.3-astra", "test/both"]
        );
        assert_eq!(
            available_models(&config, "pi", &executor, "agent")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            available_models(&config, "custom", &executor, "agent")
                .await
                .unwrap(),
            None
        );
        config
            .agents
            .overrides
            .get_mut("codex")
            .unwrap()
            .env
            .insert("CATALOG_FAIL".into(), "1".into());
        assert!(
            available_models(&config, "codex", &executor, "agent")
                .await
                .is_err()
        );
        config.pi_rpc.env.insert("CATALOG_FAIL".into(), "1".into());
        assert!(
            available_models(&config, "pi-rpc", &executor, "agent")
                .await
                .is_err()
        );
    }

    #[test]
    fn translates_catalog_config_and_rejects_ambiguous_arguments() {
        for option in [
            vec!["-c", "model_catalog_json=\"/tmp/catalog.json\""],
            vec!["--config", "model_catalog_json=\"/tmp/catalog.json\""],
            vec!["--config=model_catalog_json=\"/tmp/catalog.json\""],
            vec!["-cmodel_catalog_json=\"/tmp/catalog.json\""],
            vec!["-c=model_catalog_json=\"/tmp/catalog.json\""],
        ] {
            let args: Vec<_> = option.into_iter().map(str::to_owned).collect();
            assert_eq!(
                codex_app_server_args(&args).unwrap(),
                [
                    "app-server",
                    "--listen",
                    "stdio://",
                    "-c",
                    "model_catalog_json=\"/tmp/catalog.json\""
                ]
            );
        }
        for args in [
            vec!["--profile", "custom"],
            vec!["-c"],
            vec!["-c", "unknown_setting=true"],
            vec!["--cd", "/tmp"],
            vec!["a prompt"],
            vec!["--model"],
        ] {
            assert!(
                codex_app_server_args(&args.into_iter().map(str::to_owned).collect::<Vec<_>>())
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn codex_discovery_uses_overridden_catalog_and_skips_unsupported_launches() {
        let mut config = Config::default();
        let cfg = crate::config::AgentConfig {
            command: Some(fixture()),
            args: Some(
                [
                    "-c",
                    "model_catalog_json=\"/tmp/catalog.json\"",
                    "--config=model_provider=\"test\"",
                    "-cmodel_providers.test.name=\"Test\"",
                ]
                .map(str::to_owned)
                .to_vec(),
            ),
            env: [("CATALOG_REQUIRE_CONFIG".into(), "1".into())].into(),
            ..Default::default()
        };
        config.agents.overrides.insert("codex".into(), cfg);
        let executor = Executor::direct();
        assert_eq!(
            available_models(&config, "codex", &executor, "agent")
                .await
                .unwrap()
                .map(|catalog| catalog.models),
            Some(vec!["configured-catalog-model".into(), "second".into()])
        );
        let cfg = config.agents.overrides.get_mut("codex").unwrap();
        cfg.command = Some("must-not-be-launched".into());
        cfg.args = Some(["exec", "--profile", "custom"].map(str::to_owned).to_vec());
        assert_eq!(
            available_models(&config, "codex", &executor, "agent")
                .await
                .unwrap(),
            None
        );
    }

    #[test]
    fn pi_levels_follow_the_model_map_and_exclude_disabled_and_invalid_keys() {
        let catalog = pi_models(
            &json!({"models": [
                {"provider":"a", "id":"same", "reasoning":true, "thinkingLevelMap":{
                    "minimal": null, "high":null, "xhigh":"high", "max":"max", "off":null,
                    "--flag":"bad", "new-mode":"opaque", "persistent":null
                }},
                {"provider":"b", "id":"same", "reasoning":false},
                {"provider":"c", "id":"same"}
            ]}),
            false,
        )
        .unwrap();
        assert_eq!(
            catalog.reasoning_efforts["a/same"],
            ["low", "medium", "xhigh", "max", "new-mode"]
        );
        assert_eq!(catalog.reasoning_efforts["b/same"], ["off"]);
        assert!(!catalog.reasoning_efforts.contains_key("c/same"));
    }

    #[test]
    fn persistent_extension_is_scoped_to_supported_astra_transports() {
        let data = json!({"models": [
            {"provider":"openai-codex", "id":"gpt-6.3-astra", "api":"openai-codex-responses", "reasoning":true},
            {"provider":"openai", "id":"gpt-6.3-astra", "api":"openai-responses", "reasoning":true},
            {"provider":"openai", "id":"gpt-6.3-astra-healthcare", "api":"openai-responses", "reasoning":true},
            {"provider":"other", "id":"gpt-6.3-astra", "api":"openai-responses", "reasoning":true}
        ]});
        let catalog = pi_models(&data, true).unwrap();
        let supported: Vec<_> = catalog
            .reasoning_efforts
            .iter()
            .filter(|(_, levels)| levels.iter().any(|level| level == "persistent"))
            .map(|(model, _)| model.as_str())
            .collect();
        assert_eq!(
            supported,
            ["openai-codex/gpt-6.3-astra", "openai/gpt-6.3-astra"]
        );
    }

    #[test]
    fn pi_catalog_preserves_provider_identity() {
        assert_eq!(
            pi_models(
                &json!({"models": [
                    {"provider": "one", "id": "shared"},
                    {"provider": "two", "id": "shared"}
                ]}),
                false
            )
            .unwrap()
            .models,
            ["one/shared", "two/shared"]
        );
        assert!(pi_models(&json!({"models": [{"id": "missing-provider"}]}), false).is_err());
        assert!(pi_models(&json!({}), false).is_err());
    }
}
