//! HTTP webhook receiver.
//!
//! One route per forge accepts the raw webhook, delegates verification and
//! parsing to the matching [`ForgeAdapter`], extracts `@agent` mentions, and
//! hands actionable jobs to the [`Dispatcher`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;

use crate::agent::catalog::ModelCatalog;
use crate::agent::{AgentRegistry, LiveOutput};
use crate::config::Config;
use crate::error::BotError;
use crate::forge::ForgeAdapter;
use crate::session::statistics;
use crate::session::status;
use crate::session::{Dispatcher, ThreadState, UserAgentSettings};

mod pi_admin;
#[doc(hidden)]
pub mod pi_registered;
mod provision;

type ModelCatalogCache = std::collections::HashMap<
    (String, String),
    Arc<tokio::sync::Mutex<Option<(std::time::Instant, Option<ModelCatalog>)>>>,
>;

/// Shared state for the webhook server.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub adapters: Arc<std::collections::HashMap<String, Arc<dyn ForgeAdapter>>>,
    pub agents: Arc<AgentRegistry>,
    pub dispatcher: Arc<Dispatcher>,
    /// Re-execute this binary as the agent. Integration tests run in a separate harness.
    pub forge_bot_exe: &'static str,
    /// Latest client diagnostic report uploaded from `/notifications`. The
    /// Android notification path depends on OS/browser state the server cannot
    /// see, so the page uploads its self-test here for the operator to read.
    diagnostics: Arc<Mutex<Option<serde_json::Value>>>,
    model_catalogs: Arc<Mutex<ModelCatalogCache>>,
    pi_admin: Arc<tokio::sync::Mutex<()>>,
}

impl AppState {
    pub fn new(
        config: Arc<Config>,
        adapters: std::collections::HashMap<String, Arc<dyn ForgeAdapter>>,
        agents: Arc<AgentRegistry>,
        dispatcher: Arc<Dispatcher>,
    ) -> Self {
        Self {
            config,
            adapters: Arc::new(adapters),
            agents,
            dispatcher,
            forge_bot_exe: "/proc/self/exe",
            diagnostics: Arc::new(Mutex::new(None)),
            model_catalogs: Arc::new(Mutex::new(ModelCatalogCache::new())),
            pi_admin: Arc::default(),
        }
    }
}

/// Build the axum router.
pub fn router(state: AppState) -> Router {
    let admin = Router::new()
        .route("/admin", get(admin_page))
        .route("/admin/snapshot", get(admin_json))
        .route("/admin/reset-cooldown", post(reset_cooldown))
        .route("/admin/agent-ranking", post(save_agent_ranking))
        .route("/admin/terminate-thread", post(terminate_thread))
        .route("/admin/agent-settings", post(save_agent_settings))
        .route(
            "/admin/clear-repository-settings",
            post(clear_repository_settings),
        )
        .route("/admin/users", post(provision::create))
        .route("/admin/pi-login", post(pi_admin::login))
        .route("/admin/pi-install", post(pi_admin::install))
        .route("/admin/agent-models", post(agent_models))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authenticate_admin,
        ));
    Router::new()
        .merge(admin)
        .route("/", get(root))
        .route(
            "/dashboard.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/dashboard.css"),
                )
            }),
        )
        .route("/healthz", get(healthz))
        .route("/status", get(status_page))
        .route("/status/details", get(status_details))
        .route("/status/dependencies", get(status_dependencies))
        .route("/status/details.json", get(status_details_json))
        .route("/status.json", get(status_json))
        .route("/role", get(role_page))
        .route("/role.json", get(role_json))
        .route("/statistics", get(statistics_page))
        .route("/statistics.json", get(statistics_json))
        .route("/notifications", get(notifications_page))
        .route("/notifications.json", get(notifications_json))
        .route("/notifications.webmanifest", get(notifications_manifest))
        .route("/notifications/icon.png", get(notifications_icon))
        .route("/notifications/badge.png", get(notifications_badge))
        .route(
            "/notifications/diagnostics",
            get(notifications_diagnostics).post(notifications_diagnostics_upload),
        )
        .route("/notifications/sw.js", get(notifications_service_worker))
        .route(
            "/notifications/push",
            get(push_config)
                .post(push_subscribe)
                .delete(push_unsubscribe),
        )
        .route("/notifications/ca.crt", get(notifications_ca_cert))
        .route("/notify", get(notifications_page))
        .route("/notify.json", get(notifications_json))
        .route("/webhooks/{forge}", post(receive))
        .route("/webhook/{forge}", post(receive))
        .with_state(state)
}

/// Authenticate every admin route. Basic authentication lets the browser retain
/// the credential for subsequent JSON requests; API clients can use Bearer.
async fn authenticate_admin(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if !state.config.auth {
        return next.run(request).await;
    }
    use base64::Engine;
    let credential = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, value) = value.split_once(' ')?;
            if scheme.eq_ignore_ascii_case("Bearer") {
                Some(value.as_bytes().to_vec())
            } else if scheme.eq_ignore_ascii_case("Basic") {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(value)
                    .ok()?;
                decoded.strip_prefix(b"operator:").map(<[u8]>::to_vec)
            } else {
                None
            }
        });
    let authenticated = state
        .config
        .admin_token
        .as_deref()
        .filter(|token| !token.is_empty())
        .zip(credential.as_deref())
        .is_some_and(|(expected, supplied)| {
            crate::forge::constant_time_eq(expected.as_bytes(), supplied)
        });
    if authenticated {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(
                header::WWW_AUTHENTICATE,
                "Basic realm=\"forge-bot admin\", charset=\"UTF-8\"",
            )],
        )
            .into_response()
    }
}

/// Index of the browser pages. Clients that prefer HTML (see
/// [`accepts_html`]) get an HTML page linking to every GET page; other clients
/// keep the JSON summary. Both representations vary on `Accept`, so shared
/// caches never hand one representation to a client that asked for the other.
async fn root(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !accepts_html(&headers) {
        // Public completion hints only. Never run operator catalog discovery here.
        let mut models_by_agent = BTreeMap::<_, BTreeSet<_>>::new();
        for (agent, model) in state.dispatcher.reported_models() {
            if !model.is_empty() && !model.contains(char::is_whitespace) {
                models_by_agent.entry(agent).or_default().insert(model);
            }
        }
        return (
            [(header::VARY, "Accept")],
            Json(json!({
                "name": "forge-bot",
                "version": env!("CARGO_PKG_VERSION"),
                "forges": state.adapters.keys().collect::<Vec<_>>(),
                "agents": state.agents.names(),
                "models_by_agent": models_by_agent,
                "mention": state.config.trigger(),
                "mentions": state.dispatcher.identities().users().iter()
                    .filter(|user| user.is_agent())
                    .map(|user| user.trigger())
                    .collect::<Vec<_>>(),
                "effort_levels": crate::agent::EFFORT_LEVELS,
                "status": "/status",
                "statistics": "/statistics",
                "role": "/role",
                "admin": "/admin",
                "notifications": "/notifications",
            })),
        )
            .into_response();
    }

    let forges = state
        .adapters
        .keys()
        .map(|forge| status::escape_html(forge))
        .collect::<Vec<_>>()
        .join(", ");
    let agents = state
        .agents
        .names()
        .iter()
        .map(|agent| status::escape_html(agent))
        .collect::<Vec<_>>()
        .join(", ");
    (
        [(header::VARY, "Accept")],
        Html(format!(
            include_str!("../web/index.html"),
            version = env!("CARGO_PKG_VERSION"),
            commit = env!("FORGE_BOT_COMMIT"),
            mention = status::escape_html(state.config.trigger()),
            forges = forges,
            agents = agents,
        )),
    )
        .into_response()
}

/// Whether the `Accept` header makes `text/html` the preferred representation.
///
/// Per RFC 9110 §12.5.1 the most specific matching media range decides: an
/// exact `text/html` range beats `text/*`, and `*/*` is ignored so that
/// generic clients (curl, API libraries) keep the JSON summary. Types and
/// subtypes compare case-insensitively, parameters other than `q` are
/// ignored, and a quality of zero (RFC 9110 §12.4.2) means "not acceptable".
fn accepts_html(headers: &HeaderMap) -> bool {
    let mut exact: Option<f32> = None;
    let mut subtype_wildcard: Option<f32> = None;
    for value in headers.get_all(header::ACCEPT) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for range in value.split(',') {
            let mut parts = range.split(';');
            let media_type = parts.next().unwrap_or_default().trim();
            let Some(quality) = parse_quality(parts) else {
                continue;
            };
            let slot = if media_type.eq_ignore_ascii_case("text/html") {
                &mut exact
            } else if media_type.eq_ignore_ascii_case("text/*") {
                &mut subtype_wildcard
            } else {
                continue;
            };
            *slot = Some(slot.map_or(quality, |best| best.max(quality)));
        }
    }
    exact.or(subtype_wildcard).is_some_and(|q| q > 0.0)
}

/// Reads the `q` parameter from a media range's parameters; a missing `q`
/// means 1. Returns `None` for a malformed quality so the range is skipped.
fn parse_quality<'a>(parameters: impl Iterator<Item = &'a str>) -> Option<f32> {
    let mut quality = 1.0;
    for parameter in parameters {
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("q") {
            continue;
        }
        quality = parse_qvalue(value.trim())?;
    }
    Some(quality)
}

/// RFC 9110 §12.4.2 `qvalue`: `0[.0-3 digits]` or `1[.0-3 zeros]`.
fn parse_qvalue(value: &str) -> Option<f32> {
    let (whole, fraction) = match value.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (value, None),
    };
    let fraction_ok =
        |digit: fn(char) -> bool| fraction.is_none_or(|f| f.len() <= 3 && f.chars().all(digit));
    match whole {
        "0" if fraction_ok(|c| c.is_ascii_digit()) => value.parse().ok(),
        "1" if fraction_ok(|c| c == '0') => value.parse().ok(),
        _ => None,
    }
}

/// Operator controls use the same registry as dispatch and fallback selection.
#[derive(Default, serde::Deserialize)]
struct AdminScope {
    #[serde(default)]
    repository: String,
}

fn valid_repository(repository: &str) -> bool {
    let parts: Vec<_> = repository.split('/').collect();
    repository.len() <= 255
        && parts.len() == 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && *part != "."
                && *part != ".."
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        })
}

/// Reject misspelled scopes before displaying editable controls or saving them.
async fn validate_repository_scope(
    state: &AppState,
    repository: &str,
    user: Option<&str>,
) -> Result<(), (StatusCode, String)> {
    if repository.is_empty() {
        return Ok(());
    }
    if !valid_repository(repository) {
        return Err((
            StatusCode::BAD_REQUEST,
            "repository must be owner/repo\n".into(),
        ));
    }
    match state.dispatcher.repository_exists(repository, user).await {
        Ok(true) => Ok(()),
        Ok(false) => Err((
            StatusCode::NOT_FOUND,
            format!(
                "Repository `{repository}` was not found or is inaccessible. Check the repository name and bot access.\n"
            ),
        )),
        Err(error) => {
            tracing::warn!(%error, repository, "could not validate repository scope");
            Err((StatusCode::BAD_GATEWAY, "Could not validate repository with the forge. Settings were not changed; try again.\n".into()))
        }
    }
}

async fn admin_page(
    State(state): State<AppState>,
    Query(scope): Query<AdminScope>,
) -> Result<Html<String>, (StatusCode, String)> {
    let repository = scope.repository.trim();
    if let Err(error) = validate_repository_scope(&state, repository, None).await {
        let mut reset_rows = String::new();
        for id in recovery_users(&state, repository) {
            let id = status::escape_html(id);
            reset_rows.push_str(&format!(
                "<li>{id} <button data-reset-user=\"{id}\">Use bot defaults</button></li>"
            ));
        }
        if reset_rows.is_empty() {
            return Err(error);
        }
        return Ok(Html(format!(
            include_str!("../web/admin-recovery.html"),
            repository = status::escape_html(repository),
            error = status::escape_html(&error.1),
            reset_rows = reset_rows,
        )));
    }
    let mut rows = String::new();
    for AdminAgent {
        name,
        availability,
        priority,
        ..
    } in admin_agents(&state)
    {
        let ranked_attribute = if priority.is_some() {
            "data-ranked"
        } else {
            ""
        };
        let priority = priority
            .map(|index| format!("<span>{index}</span> <button data-move=\"up\">Move up</button> <button data-move=\"down\">Move down</button>"))
            .unwrap_or_else(|| "Outside automatic selection".to_owned());
        let name = status::escape_html(&name);
        rows.push_str(&format!(
            include_str!("../web/admin-row.html"),
            availability = availability,
            priority = priority,
            ranked_attribute = ranked_attribute,
            name = name
        ));
    }
    let user_rows = agent_user_rows(&state, repository);
    let thread_rows = admin_thread_rows(&state);
    Ok(Html(format!(
        include_str!("../web/admin.html"),
        capacity = worker_capacity_summary(&state.dispatcher.capacity()),
        rows = rows,
        provisioning_error =
            status::escape_html(provision::setup_error(&state.config).unwrap_or_default()),
        user_rows = user_rows,
        repository = status::escape_html(repository),
        thread_rows = thread_rows
    )))
}

fn recovery_users<'a>(state: &'a AppState, repository: &str) -> Vec<&'a str> {
    if !valid_repository(repository) {
        return Vec::new();
    }
    state
        .config
        .users
        .iter()
        .filter(|(id, user)| {
            user.role.is_agent()
                && state
                    .dispatcher
                    .repository_settings(repository, id)
                    .is_some()
        })
        .map(|(id, _)| id.as_str())
        .collect()
}

#[derive(serde::Serialize)]
struct AdminAgent {
    name: String,
    availability: String,
    priority: Option<usize>,
    effort_levels: &'static [&'static str],
}

fn admin_agents(state: &AppState) -> Vec<AdminAgent> {
    let ranked = state.agents.ordered_names();
    let mut names = ranked.clone();
    names.extend(
        state
            .agents
            .names()
            .into_iter()
            .filter(|name| !ranked.contains(name)),
    );
    names
        .into_iter()
        .map(|name| {
            let availability = match state.agents.cooldown_remaining(&name) {
                Some(remaining) => format!(
                    "{} ({} seconds remaining)",
                    state
                        .agents
                        .unavailable_reason(&name)
                        .map(|reason| reason.label())
                        .unwrap_or("unavailable"),
                    remaining.as_secs().saturating_add(1),
                ),
                None => "Available".to_owned(),
            };
            AdminAgent {
                effort_levels: admin_effort_levels(&state.agents, &name),
                priority: ranked
                    .iter()
                    .position(|candidate| candidate == &name)
                    .map(|index| index + 1),
                name,
                availability,
            }
        })
        .collect()
}

/// Operator snapshot for clients that use the existing JSON mutation routes.
async fn admin_json(State(state): State<AppState>, Query(scope): Query<AdminScope>) -> Response {
    let repository = scope.repository.trim();
    if let Err(error) = validate_repository_scope(&state, repository, None).await {
        let users = recovery_users(&state, repository);
        if users.is_empty() {
            return error.into_response();
        }
        return fresh(Json(json!({
            "repository": repository,
            "scope_error": error.1.trim(),
            "recovery_users": users,
        })));
    }
    let threads = match admin_threads(&state) {
        Ok(threads) => threads,
        Err(error) => return thread_status_error(error).into_response(),
    };
    let provisioning_error = provision::setup_error(&state.config);
    fresh(Json(json!({
        "repository": repository,
        "capacity": worker_capacity_summary(&state.dispatcher.capacity()),
        "agents": admin_agents(&state),
        "provisioning": provisioning_error.is_none(),
        "provisioning_error": provisioning_error,
        "users": admin_users(&state, repository),
        "threads": threads,
    })))
}

#[derive(serde::Deserialize)]
struct AgentRankingRequest {
    agents: Vec<String>,
}

async fn save_agent_ranking(
    State(state): State<AppState>,
    Json(request): Json<AgentRankingRequest>,
) -> Response {
    if !state.agents.set_ranking(request.agents) {
        return (
            StatusCode::BAD_REQUEST,
            "ranking must contain every automatic-selection agent exactly once\n",
        )
            .into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

/// One sentence describing worker slots, so an operator can see whether new
/// mentions will start at once or wait behind the running conversations.
fn worker_capacity_summary(capacity: &crate::session::queue::Capacity) -> String {
    let plural = |n: usize, word: &str| {
        if n == 1 {
            format!("{n} {word}")
        } else {
            format!("{n} {word}s")
        }
    };
    let queued = if capacity.queued == 0 {
        "no jobs queued".to_owned()
    } else {
        format!("{} queued", plural(capacity.queued, "job"))
    };
    format!(
        "{} of {} busy, {} free; {}.",
        capacity.busy,
        plural(capacity.workers, "worker slot"),
        capacity.free(),
        queued,
    )
}

#[derive(serde::Deserialize)]
struct ModelCatalogRequest {
    user: String,
    #[serde(default)]
    repository: String,
    /// Preview an adapter without changing the user's saved/runtime settings.
    /// Omitted uses the runtime choice; empty uses configuration.
    agent: Option<String>,
}

async fn agent_models(
    State(state): State<AppState>,
    Json(request): Json<ModelCatalogRequest>,
) -> Response {
    let Some(user) = state
        .config
        .users
        .get(&request.user)
        .filter(|user| user.role.is_agent())
    else {
        return (StatusCode::BAD_REQUEST, "unknown agent user\n").into_response();
    };
    if !request.repository.is_empty() && !valid_repository(&request.repository) {
        return (StatusCode::BAD_REQUEST, "repository must be owner/repo\n").into_response();
    }
    let name = if let Some(agent) = &request.agent {
        (!agent.is_empty()).then(|| agent.clone())
    } else {
        state
            .dispatcher
            .repository_agent(&request.repository, &request.user)
    }
    .or_else(|| {
        (!request.repository.is_empty())
            .then(|| state.dispatcher.user_agent(&request.user))
            .flatten()
    })
    .or_else(|| user.agent.clone())
    .unwrap_or_else(|| state.agents.default_name());
    if state.agents.get(&name).is_err() {
        return (StatusCode::BAD_REQUEST, "unknown agent\n").into_response();
    }
    let catalog = match user_model_catalog(&state, &request.user, &name, user).await {
        Ok(catalog) => catalog,
        Err(error) => {
            tracing::warn!(user = %request.user, agent = %name, %error, "model discovery failed");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "Model discovery unavailable; saved and custom choices are still usable.\n",
            )
                .into_response();
        }
    };
    let supported = catalog.is_some();
    let catalog = catalog.unwrap_or_default();
    let mut response = json!({"supported": supported, "models": catalog.models});
    if !catalog.reasoning_efforts.is_empty() {
        response["reasoning_efforts"] = json!(catalog.reasoning_efforts);
    }
    Json(response).into_response()
}

/// Use the same catalog for the menu and for validating a submitted Pi choice.
async fn user_model_catalog(
    state: &AppState,
    id: &str,
    name: &str,
    user: &crate::config::UserConfig,
) -> crate::error::Result<Option<ModelCatalog>> {
    // Cache by user AND resolved adapter: changing ranking can change the
    // default adapter, and different accounts have different provider access.
    let cache = state
        .model_catalogs
        .lock()
        .expect("model catalog mutex poisoned")
        .entry((id.to_owned(), name.to_owned()))
        .or_default()
        .clone();
    let mut cached = cache.lock().await;
    let mut catalog = if let Some((_, catalog)) = cached
        .as_ref()
        .filter(|(at, _)| at.elapsed() < std::time::Duration::from_secs(300))
    {
        catalog.clone()
    } else {
        let mut catalog = crate::agent::catalog::available_models(
            &state.config,
            name,
            state.dispatcher.executor(),
            &user.host_user,
        )
        .await?;
        if let Some(catalog) = &mut catalog {
            catalog.models.sort();
            catalog.models.dedup();
        }
        *cached = Some((std::time::Instant::now(), catalog.clone()));
        catalog
    };
    // The empty menu value restores agent_model, not necessarily the model
    // active in Pi's read-only discovery process. Ranking can change at runtime.
    if name == "pi-rpc"
        && user
            .agent
            .as_deref()
            .unwrap_or(&state.agents.default_name())
            == name
        && let Some(model) = user.agent_model.as_deref().filter(|id| !id.is_empty())
        && let Some(catalog) = &mut catalog
    {
        catalog.reasoning_efforts.remove("");
        if let Some(levels) = catalog.reasoning_efforts.get(model).cloned() {
            catalog.reasoning_efforts.insert(String::new(), levels);
        }
    }
    Ok(catalog)
}

/// Longest model ID an operator may enter. Real identifiers are far shorter;
/// the cap only bounds what a single request can store.
const MAX_MODEL_LEN: usize = 200;

#[derive(Default, serde::Serialize)]
struct AdminUser {
    id: String,
    agent: Option<String>,
    default_agent: String,
    configured_agent: String,
    configured_model: Option<String>,
    model: Option<String>,
    models: std::collections::BTreeSet<String>,
    effort: Option<String>,
    fast_mode: bool,
}

/// Only expose the adapter and model settings needed for the operator controls.
fn admin_users(state: &AppState, repository: &str) -> Vec<AdminUser> {
    let reported_models = state.dispatcher.reported_models();
    let default_agent = state.agents.default_name();
    let mut rows = Vec::new();
    for (id, user) in &state.config.users {
        if !user.role.is_agent() {
            continue;
        }
        let configured = user.agent.as_deref().unwrap_or(&default_agent);
        let bot_agent = state.dispatcher.user_agent(id);
        let default = if repository.is_empty() {
            configured
        } else {
            bot_agent.as_deref().unwrap_or(configured)
        };
        let current = state.dispatcher.repository_agent(repository, id);
        let agent = current.as_deref().unwrap_or(default);
        let settings = state
            .dispatcher
            .repository_settings(repository, id)
            .unwrap_or_else(|| state.dispatcher.user_settings(id));
        let settings = if settings.agent.as_deref() == Some(agent) {
            settings
        } else {
            UserAgentSettings::default()
        };
        let models = state
            .config
            .users
            .iter()
            .filter(|(_, candidate)| candidate.role.is_agent())
            .flat_map(|(candidate_id, candidate)| {
                let configured = candidate.agent.as_deref().unwrap_or(&default_agent);
                let selected = state.dispatcher.user_agent(candidate_id);
                let effective = selected.as_deref().unwrap_or(configured);
                [
                    candidate
                        .agent_model
                        .clone()
                        .filter(|_| configured == agent),
                    (effective == agent)
                        .then(|| {
                            let settings = state.dispatcher.user_settings(candidate_id);
                            (settings.agent.as_deref() == Some(effective))
                                .then_some(settings.model)
                                .flatten()
                        })
                        .flatten(),
                ]
            })
            .flatten()
            .chain(
                reported_models
                    .iter()
                    .filter(|(reporting_agent, _)| reporting_agent == agent)
                    .map(|(_, model)| model.clone()),
            )
            .chain(settings.model.iter().cloned())
            .filter(|model| !model.is_empty())
            .collect();
        rows.push(AdminUser {
            id: id.clone(),
            default_agent: default.to_owned(),
            configured_agent: configured.to_owned(),
            configured_model: user.agent_model.clone(),
            agent: current,
            model: settings.model,
            models,
            effort: settings.effort,
            fast_mode: settings.fast_mode,
        });
    }
    rows
}

fn agent_user_rows(state: &AppState, repository: &str) -> String {
    let mut rows = String::new();
    for user in admin_users(state, repository) {
        let agent = user.agent.as_deref().unwrap_or(&user.default_agent);
        let levels = admin_effort_levels(&state.agents, agent);
        let mut agent_options = format!(
            "<option value=\"\"{} data-effort-levels=\"{}\">Configured default ({})</option>",
            if user.agent.is_none() {
                " selected"
            } else {
                ""
            },
            admin_effort_levels(&state.agents, &user.default_agent).join(" "),
            status::escape_html(&user.default_agent),
        );
        for name in state.agents.names() {
            let selected = if user.agent.as_deref() == Some(&name) {
                " selected"
            } else {
                ""
            };
            agent_options.push_str(&format!(
                "<option value=\"{}\"{selected} data-effort-levels=\"{}\">{}</option>",
                status::escape_html(&name),
                admin_effort_levels(&state.agents, &name).join(" "),
                status::escape_html(&name),
            ));
        }
        rows.push_str(&format!(
            include_str!("../web/admin-user-row.html"),
            user = status::escape_html(&user.id),
            default_agent = status::escape_html(&user.default_agent),
            agent_options = agent_options,
            model_options = model_options(&user),
            effort_disabled = if levels.is_empty() { " disabled" } else { "" },
            effort_options = effort_options(user.effort.as_deref(), levels),
            fast_mode = if !supports_fast_mode(agent) {
                " disabled"
            } else if user.fast_mode {
                " checked"
            } else {
                ""
            },
        ));
    }
    if rows.is_empty() {
        rows.push_str(r#"<tr class="empty"><td colspan="5">No configured agent users.</td></tr>"#);
    }
    rows
}

fn model_options(user: &AdminUser) -> String {
    let agent = user.agent.as_deref().unwrap_or(&user.default_agent);
    let default_label = user
        .configured_model
        .as_ref()
        .filter(|_| agent == user.configured_agent)
        .map(|model| format!("Configured default ({model})"))
        .unwrap_or_else(|| "Agent default".to_owned());
    let mut options = format!(
        "<option value=\"\"{}>{}</option>",
        if user.model.is_none() {
            " selected"
        } else {
            ""
        },
        status::escape_html(&default_label),
    );
    for model in &user.models {
        let escaped = status::escape_html(model);
        options.push_str(&format!(
            "<option value=\"{escaped}\"{}>{escaped}</option>",
            if user.model.as_ref() == Some(model) {
                " selected"
            } else {
                ""
            },
        ));
    }
    options.push_str("<option data-custom-model>Custom model…</option>");
    options
}

fn supports_fast_mode(agent: &str) -> bool {
    matches!(agent, "codex" | "pi-rpc")
}

fn admin_effort_levels(agents: &AgentRegistry, name: &str) -> &'static [&'static str] {
    if !agents.get(name).is_ok_and(|agent| agent.supports_effort()) {
        return &[];
    }
    crate::agent::effort_levels(name)
}

/// `<option>`s for the effort select. The empty choice keeps the agent's own
/// default. An agent without effort support gets one disabled explanation.
fn effort_options(current: Option<&str>, levels: &[&str]) -> String {
    if levels.is_empty() {
        return "<option value=\"\">Not supported by this agent</option>".to_owned();
    }
    let mut options = String::from("<option value=\"\">Agent default</option>");
    // A saved Pi level may only be advertised by its asynchronously loaded catalog.
    if let Some(saved) = current.filter(|level| !levels.contains(level)) {
        let saved = status::escape_html(saved);
        options.push_str(&format!(
            "<option value=\"{saved}\" selected>{saved}</option>"
        ));
    }
    for &level in levels {
        let selected = if current == Some(level) {
            " selected"
        } else {
            ""
        };
        options.push_str(&format!(
            "<option value=\"{level}\"{selected}>{level}</option>"
        ));
    }
    options
}

fn admin_threads(state: &AppState) -> crate::error::Result<Vec<status::ThreadStatus>> {
    let mut threads = state.dispatcher.admin_threads()?;
    threads.retain(|thread| thread.state.active());
    Ok(threads)
}

/// Include the expected state so a stale button cannot stop a different kind of work.
fn admin_thread_rows(state: &AppState) -> String {
    let threads = match admin_threads(state) {
        Ok(threads) if threads.is_empty() => {
            return r#"<tr class="empty"><td colspan="4">No running or queued threads.</td></tr>"#
                .to_owned();
        }
        Ok(threads) => threads,
        Err(error) => {
            tracing::warn!(%error, "failed to list threads for the admin page");
            return r#"<tr class="empty"><td colspan="4">Could not load threads.</td></tr>"#
                .to_owned();
        }
    };
    let now = chrono::Utc::now();
    let mut rows = String::new();
    for thread in &threads {
        let number = thread.number.map(|n| format!(" #{n}")).unwrap_or_default();
        let activity = match thread.running_since {
            Some(since) => format!("Running · {}", status::humanize_age(now, since)),
            None => format!("Queued ({})", thread.queued),
        };
        rows.push_str(&format!(
            include_str!("../web/admin-thread-row.html"),
            location = status::escape_html(&thread.location),
            repository = status::escape_html(&thread.repository),
            number = status::escape_html(&number),
            kind = status::escape_html(&thread.thread_type.replace('_', " ")),
            agent = status::escape_html(&thread.agent),
            worker = status::escape_html(thread.worker.as_deref().unwrap_or_default()),
            activity = status::escape_html(&activity),
            state = thread.state.label(),
            key = status::escape_html(&thread.key),
        ));
    }
    rows
}

#[derive(serde::Deserialize)]
struct TerminateThread {
    key: String,
    state: Option<ThreadState>,
}

// Same JSON-only guard as cooldown resets: a cross-origin form cannot stop a run.
async fn terminate_thread(
    State(state): State<AppState>,
    Json(request): Json<TerminateThread>,
) -> Response {
    let result = match request.state {
        Some(ThreadState::Idle | ThreadState::Zombie) => Ok(false),
        Some(ThreadState::Queued) => state.dispatcher.terminate_queued(&request.key).await,
        Some(ThreadState::Running) => Ok(state.dispatcher.terminate(&request.key)),
        None if state.dispatcher.terminate(&request.key) => Ok(true),
        None => state.dispatcher.terminate_queued(&request.key).await,
    };
    match result {
        Ok(true) => {
            tracing::info!(key = %request.key, "thread terminated by admin");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, "thread is no longer in that state\n").into_response(),
        Err(error) => {
            tracing::error!(%error, key = %request.key, "failed to cancel queued jobs");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not cancel queued jobs\n",
            )
                .into_response()
        }
    }
}

// Like individual resets, allow removal even when forge access has been lost.
async fn clear_repository_settings(
    State(state): State<AppState>,
    Json(scope): Json<AdminScope>,
) -> Response {
    let repository = scope.repository.trim();
    if !valid_repository(repository) {
        return (StatusCode::BAD_REQUEST, "repository must be owner/repo\n").into_response();
    }
    match state.dispatcher.clear_repository_settings(repository) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            tracing::warn!(%error, repository, "failed to clear repository settings");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to clear repository settings\n",
            )
                .into_response()
        }
    }
}

#[derive(serde::Deserialize)]
struct AgentSettingsRequest {
    user: String,
    #[serde(default)]
    repository: String,
    #[serde(default)]
    reset: bool,
    #[serde(default)]
    persist: bool,
    /// Omitted preserves the runtime choice; empty restores configuration.
    agent: Option<String>,
    /// Empty restores the configured `agent_model`.
    #[serde(default)]
    model: String,
    /// Empty restores the agent's own effort default.
    #[serde(default)]
    effort: String,
    #[serde(default)]
    fast_mode: bool,
}

// JSON-only, like the other admin controls, so a cross-origin form cannot
// change a user's run settings.
async fn save_agent_settings(
    State(state): State<AppState>,
    Json(request): Json<AgentSettingsRequest>,
) -> Response {
    let Some(user) = state
        .config
        .users
        .get(&request.user)
        .filter(|user| user.role.is_agent())
    else {
        return (StatusCode::NOT_FOUND, "unknown agent user\n").into_response();
    };
    let repository = request.repository.trim();
    if !repository.is_empty() && !valid_repository(repository) {
        return (StatusCode::BAD_REQUEST, "repository must be owner/repo\n").into_response();
    }
    if request.reset && !repository.is_empty() {
        return match state
            .dispatcher
            .set_repository_settings(repository, &request.user, None)
        {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to reset settings\n",
            )
                .into_response(),
        };
    }
    if let Err(error) = validate_repository_scope(&state, repository, Some(&request.user)).await {
        return error.into_response();
    }
    let selected_agent = request.agent.as_deref().filter(|name| !name.is_empty());
    if let Some(agent) = selected_agent
        && state.agents.get(agent).is_err()
    {
        return (StatusCode::BAD_REQUEST, "unknown agent\n").into_response();
    }
    let effective_agent = if request.agent.is_some() {
        selected_agent.map(str::to_owned)
    } else {
        state.dispatcher.repository_agent(repository, &request.user)
    }
    .or_else(|| {
        (!repository.is_empty())
            .then(|| state.dispatcher.user_agent(&request.user))
            .flatten()
    })
    .or_else(|| user.agent.clone())
    .unwrap_or_else(|| state.agents.default_name());
    if request.fast_mode && !supports_fast_mode(&effective_agent) {
        return (
            StatusCode::BAD_REQUEST,
            "fast mode requires Codex or Pi RPC\n",
        )
            .into_response();
    }
    let model = request.model.trim();
    if model.len() > MAX_MODEL_LEN || model.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return (StatusCode::BAD_REQUEST, "invalid model\n").into_response();
    }
    let effort = request.effort.trim();
    if !effort.is_empty() {
        let levels = admin_effort_levels(&state.agents, &effective_agent);
        if levels.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                format!("agent `{effective_agent}` does not support an effort level\n"),
            )
                .into_response();
        }
        let advertised = if effective_agent == "pi-rpc" {
            user_model_catalog(&state, &request.user, &effective_agent, user)
                .await
                .ok()
                .flatten()
                .and_then(|mut catalog| catalog.reasoning_efforts.remove(model))
        } else {
            None
        };
        if let Some(choices) = advertised {
            if !choices.iter().any(|level| level == effort) {
                return (
                    StatusCode::BAD_REQUEST,
                    "Pi does not advertise that thinking level for this model\n",
                )
                    .into_response();
            }
        } else if !levels.contains(&effort) {
            // A failed refresh must not force an operator to clear a saved level.
            let saved = state
                .dispatcher
                .repository_settings(repository, &request.user)
                .unwrap_or_else(|| state.dispatcher.user_settings(&request.user));
            if effective_agent != "pi-rpc"
                || saved.agent.as_deref() != Some("pi-rpc")
                || saved.model.as_deref().unwrap_or_default() != model
                || saved.effort.as_deref() != Some(effort)
            {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("effort must be one of {}\n", levels.join(", ")),
                )
                    .into_response();
            }
        }
    }
    let settings = UserAgentSettings {
        agent: Some(effective_agent),
        model: (!model.is_empty()).then(|| model.to_owned()),
        effort: (!effort.is_empty()).then(|| effort.to_owned()),
        fast_mode: request.fast_mode,
    };
    if !repository.is_empty() {
        return match state.dispatcher.set_repository_settings(
            repository,
            &request.user,
            Some(settings),
        ) {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => {
                tracing::warn!(%error, "failed to save repository settings");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failed to save repository settings\n",
                )
                    .into_response()
            }
        };
    }
    if let Err(error) = state.dispatcher.save_admin_settings(
        &request.user,
        settings,
        request.agent.as_deref(),
        request.persist,
    ) {
        tracing::warn!(user = %request.user, %error, "failed to save agent settings");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to save agent settings\n",
        )
            .into_response();
    }
    tracing::info!(user = %request.user, "agent settings changed by admin");
    StatusCode::NO_CONTENT.into_response()
}

#[derive(serde::Deserialize)]
struct ResetCooldown {
    agent: String,
}

// Requiring JSON keeps cross-origin HTML forms from changing cooldown state.
async fn reset_cooldown(
    State(state): State<AppState>,
    Json(request): Json<ResetCooldown>,
) -> Response {
    if state.agents.get(&request.agent).is_err() {
        return (StatusCode::NOT_FOUND, "unknown agent\n").into_response();
    }
    state.agents.mark_available(&request.agent);
    tracing::info!(agent = %request.agent, "agent cooldown reset by admin");
    StatusCode::NO_CONTENT.into_response()
}

/// Human-readable status page for every thread the bot knows about.
async fn status_page(State(state): State<AppState>, Query(query): Query<StatusQuery>) -> Response {
    match state.dispatcher.status_threads(query.q.as_deref()).await {
        Ok(threads) => fresh_html(status::render_html(&threads, query.q.as_deref())),
        Err(error) => {
            tracing::warn!(%error, "failed to build thread status");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to read thread status: {error}\n"),
            )
                .into_response()
        }
    }
}

/// Run history for a thread selected from the status table.
async fn status_details(
    State(state): State<AppState>,
    Query(query): Query<DetailsQuery>,
) -> Response {
    match thread_details(&state, &query.key).await {
        Ok((thread, session, live_output)) => fresh_html(status::render_live_details(
            &thread,
            session.as_ref(),
            live_output.as_ref(),
        )),
        Err(error) => error.into_response(),
    }
}

async fn status_dependencies(
    State(state): State<AppState>,
    Query(query): Query<DetailsQuery>,
) -> Response {
    let threads = match state.dispatcher.threads() {
        Ok(threads) => threads,
        Err(error) => return fresh(thread_status_error(error)),
    };
    // Keep only the selected thread and active labels during the Forgejo reads.
    let running = status::dependencies::running_agents(&threads);
    let thread = match status_thread(threads, &query.key) {
        Ok(thread) => thread,
        Err(error) => return fresh(error),
    };
    let graph = state.dispatcher.dependency_graph(&thread).await;
    fresh_html(status::dependencies::render(&thread, graph, &running))
}

async fn status_details_json(
    State(state): State<AppState>,
    Query(query): Query<DetailsQuery>,
) -> Response {
    match thread_details(&state, &query.key).await {
        Ok((thread, session, live_output)) => fresh(Json(json!({
            "thread": thread,
            "runs": session.map(|session| session.runs).unwrap_or_default(),
            "live_output": live_output.map(|output| status::recent_live_output(&output.text())),
        }))),
        Err(error) => error.into_response(),
    }
}

type ThreadDetails = (
    status::ThreadStatus,
    Option<crate::session::Session>,
    Option<LiveOutput>,
);

fn status_thread(
    threads: Vec<status::ThreadStatus>,
    key: &str,
) -> Result<status::ThreadStatus, (StatusCode, String)> {
    threads
        .into_iter()
        .find(|thread| thread.key == key)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "thread not found\n".to_owned()))
}

async fn thread_details(
    state: &AppState,
    key: &str,
) -> Result<ThreadDetails, (StatusCode, String)> {
    let (threads, session) = state
        .dispatcher
        .status_view(None, Some(key))
        .await
        .map_err(thread_status_error)?;
    let thread = status_thread(threads, key)?;
    let live_output = session
        .as_ref()
        .and_then(|session| session.runs.last())
        .filter(|run| run.finished_at.is_none())
        .and_then(|run| state.dispatcher.live_output(run.job_id));
    Ok((thread, session, live_output))
}

fn thread_status_error(error: BotError) -> (StatusCode, String) {
    tracing::warn!(%error, "failed to build thread status");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("failed to read thread status: {error}\n"),
    )
}

#[derive(serde::Deserialize)]
struct DetailsQuery {
    key: String,
}

fn fresh_html(body: String) -> Response {
    fresh(Html(body))
}

/// Keep live snapshots out of intermediary caches.
fn fresh(body: impl IntoResponse) -> Response {
    let mut response = body.into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Machine-readable form of the status page, optionally filtered by `q`.
async fn status_json(State(state): State<AppState>, Query(query): Query<StatusQuery>) -> Response {
    match state.dispatcher.status_threads(query.q.as_deref()).await {
        Ok(threads) => fresh(Json(
            json!({ "threads": status::search(&threads, query.q.as_deref()) }),
        )),
        Err(error) => {
            tracing::warn!(%error, "failed to build thread status");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": error.to_string() })),
            )
                .into_response()
        }
    }
}

const DEFAULT_DESCRIPTION: &str =
    "Responds to an issue comment with a reviewer and a human available.";
const PLANNER_DESCRIPTION: &str = "Posts a plan and asks the default agent to implement it.";
const ORCHESTRATOR_DESCRIPTION: &str = "Defines acceptance checks and dependencies, delegates each complete outcome to one agent and verifies the integrated result.";
const NAVIGATOR_DESCRIPTION: &str = "Runs three research issues per round. Checks project status and compares competing products, researches expert work, then turns public user comments into scenarios for subagents to try as users. Each step starts fresh with the original goal. It advances when no change is needed or after one agent receives the work on a new issue and Navigator verifies delivery. Chooses by scope and falls back from orchestrator to planner to default. Comments continue a saved goal conversation. Use --follow-up to discuss work before Navigator has run on the goal itself.";
const REVIEWER_DESCRIPTION: &str = "Responds to a review request on a pull request.";
const HUMAN_DESCRIPTION: &str = "Humans receive notifications and can help when an agent needs assistance. This role runs no agent and has no prompt template.";

async fn role_json() -> Response {
    let (default_prompt, default_follow_up) =
        crate::agent::role_prompts(crate::config::UserRole::Default);
    let (planner_prompt, planner_follow_up) =
        crate::agent::role_prompts(crate::config::UserRole::Planner);
    let (orchestrator_prompt, orchestrator_follow_up) =
        crate::agent::role_prompts(crate::config::UserRole::Orchestrator);
    let (navigator_prompt, navigator_follow_up) =
        crate::agent::role_prompts(crate::config::UserRole::Navigator);
    let (reviewer_prompt, reviewer_follow_up) =
        crate::agent::role_prompts(crate::config::UserRole::Reviewer);
    fresh(Json(json!({
        "roles": [
            {
                "name": "Default", "description": DEFAULT_DESCRIPTION,
                "prompt": default_prompt, "follow_up": default_follow_up,
            },
            {
                "name": "Reviewer", "description": REVIEWER_DESCRIPTION,
                "prompt": reviewer_prompt, "follow_up": reviewer_follow_up,
            },
            {
                "name": "Planner", "description": PLANNER_DESCRIPTION,
                "prompt": planner_prompt, "follow_up": planner_follow_up,
            },
            {
                "name": "Orchestrator", "description": ORCHESTRATOR_DESCRIPTION,
                "prompt": orchestrator_prompt, "follow_up": orchestrator_follow_up,
            },
            {
                "name": "Navigator", "description": NAVIGATOR_DESCRIPTION,
                "prompt": navigator_prompt, "follow_up": navigator_follow_up,
            },
            { "name": "Human", "description": HUMAN_DESCRIPTION },
        ]
    })))
}

async fn role_page() -> Response {
    let (default_prompt, default_follow_up) =
        crate::agent::role_prompts(crate::config::UserRole::Default);
    let (planner_prompt, planner_follow_up) =
        crate::agent::role_prompts(crate::config::UserRole::Planner);
    let (orchestrator_prompt, orchestrator_follow_up) =
        crate::agent::role_prompts(crate::config::UserRole::Orchestrator);
    let (navigator_prompt, navigator_follow_up) =
        crate::agent::role_prompts(crate::config::UserRole::Navigator);
    let (reviewer_prompt, reviewer_follow_up) =
        crate::agent::role_prompts(crate::config::UserRole::Reviewer);
    fresh_html(format!(
        include_str!("../web/role.html"),
        default_description = DEFAULT_DESCRIPTION,
        reviewer_description = REVIEWER_DESCRIPTION,
        planner_description = PLANNER_DESCRIPTION,
        planner_prompt = status::escape_html(&planner_prompt),
        planner_follow_up = status::escape_html(&planner_follow_up),
        orchestrator_description = ORCHESTRATOR_DESCRIPTION,
        orchestrator_prompt = status::escape_html(&orchestrator_prompt),
        orchestrator_follow_up = status::escape_html(&orchestrator_follow_up),
        navigator_description = NAVIGATOR_DESCRIPTION,
        navigator_prompt = status::escape_html(&navigator_prompt),
        navigator_follow_up = status::escape_html(&navigator_follow_up),
        human_description = HUMAN_DESCRIPTION,
        default_prompt = status::escape_html(&default_prompt),
        default_follow_up = status::escape_html(&default_follow_up),
        reviewer_prompt = status::escape_html(&reviewer_prompt),
        reviewer_follow_up = status::escape_html(&reviewer_follow_up),
    ))
}

/// Prompt-token consumption by model, agent user, repository and thread.
async fn statistics_page(State(state): State<AppState>) -> Response {
    match statistics_snapshot(&state) {
        Ok(stats) => fresh_html(statistics::render_html(&stats)),
        Err(error) => thread_status_error(error).into_response(),
    }
}

async fn statistics_json(State(state): State<AppState>) -> Response {
    match statistics_snapshot(&state) {
        Ok(stats) => fresh(Json(stats)),
        Err(error) => thread_status_error(error).into_response(),
    }
}

fn statistics_snapshot(state: &AppState) -> crate::error::Result<statistics::Statistics> {
    statistics::from_database(state.dispatcher.database(), |location| {
        state.dispatcher.web_location(location)
    })
}

/// Optional search query for the status routes: a comment or issue/PR URL.
#[derive(Debug, Default, serde::Deserialize)]
struct StatusQuery {
    q: Option<String>,
}

/// Human notification page: browser system notifications on desktop and on
/// mobile over HTTPS through a service worker.
async fn notifications_page(State(state): State<AppState>) -> Html<String> {
    let humans: Vec<String> = state
        .dispatcher
        .identities()
        .humans()
        .iter()
        .map(|human| human.login.clone())
        .collect();
    // Only offer the download when the file is actually present, so the page
    // never links to a 404.
    let ca_cert = state
        .config
        .notifications
        .ca_cert_path
        .as_ref()
        .is_some_and(|path| path.is_file());
    Html(crate::notify::render_html(&humans, ca_cert))
}

#[derive(Debug, Default, serde::Deserialize)]
struct NotificationsQuery {
    recipient: String,
    #[serde(default)]
    after: u64,
    /// Generation the page last saw. A mismatch means the server restarted and
    /// ids began again, so the cursor must be reset.
    #[serde(default)]
    generation: Option<String>,
}

/// Notifications for one human newer than `after`.
async fn notifications_json(
    State(state): State<AppState>,
    Query(query): Query<NotificationsQuery>,
) -> Response {
    if query.recipient.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing recipient" })),
        )
            .into_response();
    }
    let notifier = state.dispatcher.notifier();
    let generation = notifier.generation();
    let notifications = notifier.since(&query.recipient, query.after, query.generation.as_deref());
    fresh(Json(json!({
        "generation": generation,
        "notifications": notifications,
    })))
}

/// The web app manifest linked from the notification page, so an iOS or
/// Android "Add to Home Screen" install is a standalone app rather than a
/// bookmark.
async fn notifications_manifest() -> Response {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/manifest+json",
        )],
        crate::notify::manifest_json(),
    )
        .into_response()
}

/// The notification large icon (also the web app icon).
async fn notifications_icon() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "image/png")],
        axum::body::Bytes::from_static(crate::notify::notification_icon_png()),
    )
        .into_response()
}

/// The monochrome badge Android uses for the status-bar icon.
async fn notifications_badge() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "image/png")],
        axum::body::Bytes::from_static(crate::notify::notification_badge_png()),
    )
        .into_response()
}

/// Upload a diagnostic report from the notification page.
async fn notifications_diagnostics_upload(
    State(state): State<AppState>,
    Json(report): Json<serde_json::Value>,
) -> Response {
    if !report.is_object() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "diagnostics must be a JSON object" })),
        )
            .into_response();
    }
    tracing::info!(report = %report, "received notification diagnostics");
    *state
        .diagnostics
        .lock()
        .expect("diagnostics mutex poisoned") = Some(report);
    StatusCode::NO_CONTENT.into_response()
}

/// Return the most recently uploaded diagnostic report.
async fn notifications_diagnostics(State(state): State<AppState>) -> Response {
    match state
        .diagnostics
        .lock()
        .expect("diagnostics mutex poisoned")
        .clone()
    {
        Some(report) => Json(report).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no diagnostics uploaded yet" })),
        )
            .into_response(),
    }
}

/// The optional CA certificate offered as a download on the notification page,
/// so a mobile device can install the private CA and register the notification
/// service worker.
async fn notifications_ca_cert(State(state): State<AppState>) -> Response {
    let Some(path) = state.config.notifications.ca_cert_path.as_ref() else {
        return (StatusCode::NOT_FOUND, "no CA certificate configured\n").into_response();
    };
    match std::fs::read(path) {
        Ok(bytes) => (
            [
                (
                    axum::http::header::CONTENT_TYPE,
                    "application/x-x509-ca-cert",
                ),
                (
                    axum::http::header::CONTENT_DISPOSITION,
                    "attachment; filename=\"forge-bot-ca.crt\"",
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "failed to read CA certificate");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to read CA certificate\n",
            )
                .into_response()
        }
    }
}

/// The service worker the notification page registers so mobile browsers can
/// use `ServiceWorkerRegistration.showNotification`.
async fn notifications_service_worker() -> Response {
    (
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/javascript; charset=utf-8",
            ),
            (
                axum::http::header::HeaderName::from_static("service-worker-allowed"),
                "/",
            ),
        ],
        crate::notify::service_worker_js(),
    )
        .into_response()
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, "ok\n")
}

/// Handle a webhook delivery.
#[tracing::instrument(skip_all, fields(forge = %forge, event = tracing::field::Empty, delivery_id = tracing::field::Empty))]
async fn receive(
    State(state): State<AppState>,
    Path(forge): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let Some(adapter) = state.adapters.get(&forge).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("unknown forge `{forge}`") })),
        );
    };

    let event = adapter.event(&headers);
    let delivery_id = headers
        .get("x-forgejo-delivery")
        .or_else(|| headers.get("x-gitea-delivery"))
        .or_else(|| headers.get("x-github-delivery"))
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    tracing::Span::current().record("event", &event);
    tracing::Span::current().record("delivery_id", delivery_id);

    // Verify and parse.
    let mut messages = match adapter.handle(&headers, &body) {
        Ok(messages) => messages,
        Err(BotError::Verification(reason)) => {
            tracing::warn!(forge = %forge, %reason, "rejected webhook");
            return (StatusCode::UNAUTHORIZED, Json(json!({ "error": reason })));
        }
        Err(error) => {
            tracing::warn!(forge = %forge, %error, "failed to handle webhook");
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": error.to_string() })),
            );
        }
    };

    let mut merge_failed = false;
    if forge == "forgejo"
        && matches!(
            event.as_str(),
            "issues" | "pull_request" | "pull_request_approved"
        )
        && let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&body)
        && let Some(repo) = payload["repository"]["full_name"].as_str()
    {
        if event == "issues"
            && payload["action"] == "closed"
            && payload["issue"]["pull_request"].is_null()
            && let Some(number) = payload["issue"]["number"].as_u64()
        {
            state.dispatcher.issue_closed(repo, number).await;
        } else if event != "issues"
            && let Some(number) = payload["pull_request"]["number"].as_u64()
        {
            // Empty reviews still count. A failed merge check must not swallow
            // review mentions or prevent reconciliation of an actual merge.
            if event == "pull_request_approved"
                && let Err(error) = state
                    .dispatcher
                    .check_pull(repo, number, crate::forge_api::MergeEvent::Approval)
                    .await
            {
                tracing::warn!(%error, repo, number, "could not schedule approved merge");
                merge_failed = true;
            }
            state.dispatcher.pull_changed(repo, number).await;
        }
    }
    // Some forges omit part of an event from the payload; let the adapter fill
    // it in (Forgejo inline review comments).
    if let Err(error) = adapter.enrich(&mut messages, &headers, &body).await {
        tracing::warn!(forge = %forge, %error, "failed to enrich webhook");
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": error.to_string() })),
        );
    }

    let mut accepted = 0usize;
    let extracted = messages.len();
    tracing::info!(messages = extracted, "webhook messages extracted");
    for message in messages {
        tracing::info!(
            author = %message.author,
            repository = %message.repository,
            number = ?message.number,
            comment_id = ?message.comment_id,
            "processing webhook message"
        );
        // An agent that mentions a configured human is asking for help. Record
        // a notification for the web page before the agent's own comment is
        // ignored for routing. The poller shares this recorder and its dedupe,
        // so a comment seen by both ingesters notifies only once.
        state.dispatcher.record_human_notifications(&message);

        // Never react to our own comments.
        if state.dispatcher.policy().is_ignored(&message.author) {
            tracing::info!(author = %message.author, reason = "ignored_author", "webhook message skipped");
            continue;
        }

        // Explicit mode addresses a configured login; legacy mode uses the
        // global trigger. An ambiguous mention is ignored before any ack.
        let (mention, agent_name) = match state.dispatcher.route(&message) {
            Ok(Some(routed)) => routed,
            Ok(None) => {
                tracing::info!(author = %message.author, reason = "no_configured_recipient", "webhook message skipped");
                continue;
            }
            Err(BotError::Unauthorized(reason)) => {
                tracing::info!(%reason, "ignored unroutable trigger");
                continue;
            }
            Err(error) => {
                tracing::error!(%error, "failed to route trigger");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": error.to_string() })),
                );
            }
        };

        match state.dispatcher.submit(message, mention, &agent_name).await {
            Ok(Some(job_id)) => {
                accepted += 1;
                tracing::info!(%job_id, agent = %agent_name, "accepted trigger");
            }
            Ok(None) => {}
            Err(BotError::Unauthorized(reason)) => {
                tracing::info!(%reason, "ignored unauthorized trigger");
            }
            Err(BotError::UnknownAgent(name)) => {
                tracing::warn!(agent = %name, "trigger referenced an unknown agent");
            }
            Err(error) => {
                tracing::error!(%error, "failed to enqueue job");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": error.to_string() })),
                );
            }
        }
    }

    // Automatic requests only enqueue work when their comments arrive.
    if forge == "forgejo"
        && let Err(error) = state
            .dispatcher
            .auto()
            .handle(&state.config, &state.dispatcher, &event, &body)
            .await
    {
        tracing::warn!(%error, "failed to process automatic trigger");
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": error.to_string() })),
        );
    }

    if merge_failed {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error":"could not schedule approved merge", "accepted":accepted})),
        );
    }
    tracing::info!(
        messages = extracted,
        accepted,
        "webhook processing completed"
    );
    (StatusCode::ACCEPTED, Json(json!({ "accepted": accepted })))
}

async fn push_config(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(match state.config.notifications.transport {
        crate::config::NotificationTransport::Polling => json!({"transport": "polling"}),
        crate::config::NotificationTransport::WebPush => match state.dispatcher.push() {
            Some(push) => json!({"transport": "web_push", "public_key": push.public_key}),
            None => json!({"transport": "web_push", "error":
                "Web Push requires notifications.vapid_private_key_path and notifications.vapid_subject."}),
        },
    })
}

#[derive(serde::Deserialize)]
struct PushSubscriptionRequest {
    recipient: String,
    subscription: web_push::SubscriptionInfo,
}

async fn push_subscribe(
    State(state): State<AppState>,
    Json(request): Json<PushSubscriptionRequest>,
) -> Response {
    let Some(push) = state.dispatcher.push() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if !state.dispatcher.identities().users().iter().any(|user| {
        user.role == crate::config::UserRole::Human
            && user.login.eq_ignore_ascii_case(&request.recipient)
    }) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match push.subscribe(&request.recipient, request.subscription) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => (StatusCode::BAD_REQUEST, "invalid push subscription").into_response(),
    }
}

#[derive(serde::Deserialize)]
struct PushUnsubscribeRequest {
    endpoint: String,
}

async fn push_unsubscribe(
    State(state): State<AppState>,
    Json(request): Json<PushUnsubscribeRequest>,
) -> Response {
    let Some(push) = state.dispatcher.push() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match push.unsubscribe(&request.endpoint) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::{RecentComments, delivery_key};

    #[test]
    fn model_choices_preserve_defaults_and_escape_and_deduplicate_ids() {
        let options = model_options(&AdminUser {
            model: Some("saved".into()),
            default_agent: "codex".into(),
            configured_agent: "codex".into(),
            configured_model: Some("configured".into()),
            models: ["saved", "configured", "reported", "<model\"&>"]
                .map(str::to_owned)
                .into(),
            ..AdminUser::default()
        });
        assert!(options.contains("<option value=\"saved\" selected>saved</option>"));
        assert!(options.contains("Configured default (configured)"));
        assert!(options.contains("<option value=\"configured\">configured</option>"));
        assert_eq!(options.matches("value=\"reported\"").count(), 1);
        assert!(options.contains("&lt;model&quot;&amp;&gt;"));
        assert!(!options.contains("<model"));
        assert_eq!(options.matches(" selected").count(), 1);

        let options = model_options(&AdminUser {
            models: ["reported".to_owned()].into(),
            ..AdminUser::default()
        });
        assert!(options.contains("<option value=\"\" selected>Agent default</option>"));
        assert!(!options.contains("value=\"reported\" selected"));
    }

    #[test]
    fn dedupe_remembers_and_evicts() {
        let mut recent = RecentComments::new(2);
        assert!(!recent.insert("a"));
        assert!(recent.insert("a"));
        assert!(!recent.insert("b"));
        assert!(!recent.insert("c"));
        assert!(!recent.insert("a")); // evicted
    }

    #[test]
    fn accept_header_selects_html_by_media_range() {
        let accept = |values: &[&str]| {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(header::ACCEPT, HeaderValue::from_str(value).unwrap());
            }
            accepts_html(&headers)
        };
        // No header, generic clients and JSON requests keep the JSON summary.
        assert!(!accept(&[]));
        assert!(!accept(&["*/*"]));
        assert!(!accept(&["application/json"]));
        // Browsers and explicit HTML requests get the page.
        assert!(accept(&["text/html"]));
        assert!(accept(&["text/html,application/xhtml+xml,*/*;q=0.8"]));
        assert!(accept(&["text/*"]));
        assert!(accept(&["text/html;charset=utf-8"]));
        assert!(accept(&["text/html;q=0.5"]));
        assert!(accept(&["text/html;q=0.000, text/html;q=0.1"]));
        assert!(accept(&["application/json", "text/html"]));
        // Media types compare exactly, ignoring ASCII case.
        assert!(accept(&["TEXT/HTML"]));
        assert!(!accept(&["text/html-not-really"]));
        assert!(!accept(&["text/htmlx, text/plain"]));
        // A zero quality rejects HTML even when JSON is also acceptable.
        assert!(!accept(&["application/json, text/html;q=0"]));
        assert!(!accept(&["text/html;q=0.000"]));
        assert!(!accept(&["text/html;Q=0"]));
        // The most specific range wins over a wildcard.
        assert!(!accept(&["text/*, text/html;q=0"]));
        assert!(!accept(&["text/*;q=0, text/html;q=0"]));
        assert!(accept(&["text/*;q=0, text/html"]));
        // Malformed qualities are ignored rather than treated as acceptance.
        assert!(!accept(&["text/html;q=2"]));
        assert!(!accept(&["text/html;q=abc"]));
        assert!(!accept(&["text/html;q=0.0001"]));
        assert!(!accept(&["text/html;q=-1"]));
    }

    #[test]
    fn delivery_key_uses_id_or_body_hash() {
        use crate::location::ForgeKind;
        use url::Url;

        let base = |comment_id, body: &str| crate::forge::ForgeMessage {
            forge: ForgeKind::Forgejo,
            location: Url::parse("http://forge.local/a/b/issues/3").unwrap(),
            body: body.to_owned(),
            author: "u".into(),
            repository: "a/b".into(),
            comment_id,
            review_id: None,
            number: Some(3),
            is_pull_request: false,
            linked_issue: None,
            event: "issues".into(),
            title: None,
            reply_target: Default::default(),
        };

        // Comments key on their id.
        assert_eq!(delivery_key(&base(Some(5), "hi")), "forgejo:a/b:c5");

        // Descriptions key on the body, so an edit is a new delivery but a
        // re-delivery of the same text is not.
        let first = delivery_key(&base(None, "@agent do it"));
        assert_eq!(first, delivery_key(&base(None, "@agent do it")));
        assert_ne!(first, delivery_key(&base(None, "@agent do it now")));
    }
}
