//! Configuration loading.
//!
//! Configuration is read from a TOML file (path given by `FORGE_BOT_CONFIG`,
//! defaulting to `forge-bot.toml`) and then selectively overridden by
//! environment variables so that secrets never have to live in the file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{BotError, Result};

/// Fully resolved bot configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Optional TOML source for checking pending account changes before provisioning.
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
    /// Address the webhook server binds to.
    pub bind: String,
    /// Enable operator authentication on /admin routes. Defaults to false.
    pub auth: bool,
    /// Operator credential for /admin when auth is enabled. Missing or empty denies access.
    pub admin_token: Option<String>,
    /// Trigger string users mention, e.g. `@agent`.
    pub mention: String,
    /// Agents to try in order. The first registered agent handles mentions
    /// without an explicit selector; an empty list uses the built-in order.
    pub agent_sequence: Vec<String>,
    /// Per-forge adapter configuration. Flattened so `[forgejo]`,
    /// `[github]` and `[gitlab]` are top-level tables.
    #[serde(flatten)]
    pub forges: Forges,
    pub policy: PolicyConfig,
    pub workspace: WorkspaceConfig,
    /// How agent and workspace processes are launched. Every run is forked
    /// into a per-run cgroup and dropped to its `host_user` before `exec`.
    pub executor: ExecutorConfig,
    pub reply: ReplyConfig,
    pub session: SessionConfig,
    pub agents: AgentConfigs,
    /// Behaviour when an agent hits a quota, rate or capacity limit.
    /// `[quota]` is accepted as a backwards-compatible alias.
    #[serde(alias = "quota")]
    pub capacity: CapacityConfig,
    /// Long-lived Pi RPC agent pool (`pi-rpc` adapter).
    pub pi_rpc: PiRpcConfig,
    /// Forge polling ingester, used when webhooks cannot be configured.
    pub poller: PollerConfig,
    /// Browser notification page options.
    pub notifications: NotificationsConfig,
    /// Optional outbound alerts to the desktop pet.
    pub pet: PetConfig,
    /// Explicit agent users, keyed by a stable `user_id`.
    ///
    /// At least one entry is required; the bot no longer runs a single
    /// implicit account. Exactly one entry must be the default.
    pub users: BTreeMap<String, UserConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            source_path: None,
            bind: "0.0.0.0:8080".to_owned(),
            auth: false,
            admin_token: None,
            mention: "@agent".to_owned(),
            agent_sequence: Vec::new(),
            forges: Forges::default(),
            policy: PolicyConfig::default(),
            workspace: WorkspaceConfig::default(),
            executor: ExecutorConfig::default(),
            reply: ReplyConfig::default(),
            session: SessionConfig::default(),
            agents: AgentConfigs::default(),
            capacity: CapacityConfig::default(),
            pi_rpc: PiRpcConfig::default(),
            poller: PollerConfig::default(),
            notifications: NotificationsConfig::default(),
            pet: PetConfig::default(),
            users: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Serving webhook endpoints requires a nonempty secret for every configured forge.
    /// Poll-only mode deliberately does not call this validation.
    pub fn validate_webhook_secrets(&self) -> Result<()> {
        for (name, secret) in [
            (
                "forgejo",
                self.forges
                    .forgejo
                    .as_ref()
                    .map(|f| f.webhook_secret.as_deref()),
            ),
            (
                "github",
                self.forges
                    .github
                    .as_ref()
                    .map(|f| f.webhook_secret.as_deref()),
            ),
            (
                "gitlab",
                self.forges
                    .gitlab
                    .as_ref()
                    .map(|f| f.webhook_secret.as_deref()),
            ),
        ] {
            if secret.is_some_and(|s| s.is_none_or(str::is_empty)) {
                return Err(BotError::Config(format!(
                    "{name}: webhook server requires a nonempty webhook_secret; use poll mode without webhooks"
                )));
            }
        }
        Ok(())
    }

    /// Load configuration from the given path (or the `FORGE_BOT_CONFIG`
    /// environment variable) and apply environment overrides.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let env_path = std::env::var("FORGE_BOT_CONFIG").ok().map(PathBuf::from);
        let path = path.map(Path::to_path_buf).or(env_path);

        let mut config = match &path {
            Some(path) => {
                if path.exists() {
                    let raw = std::fs::read_to_string(path)?;
                    toml::from_str(&raw).map_err(|e| {
                        BotError::Config(format!("failed to parse {}: {e}", path.display()))
                    })?
                } else {
                    Config::default()
                }
            }
            None => Config::default(),
        };

        config.source_path = path;
        config.apply_defaults();
        config.apply_env();
        config.validate_agent_backends()?;
        Ok(config)
    }

    pub(crate) fn validate_agent_backends(&self) -> Result<()> {
        use crate::agent::{catalog::codex_app_server_args, registry::BUILTIN_AGENTS};

        for name in self
            .agent_sequence
            .iter()
            .chain(self.users.values().filter_map(|user| user.agent.as_ref()))
            .chain(self.agents.overrides.keys())
        {
            if !BUILTIN_AGENTS.contains(&name.as_str()) {
                return Err(BotError::Config(format!(
                    "unsupported agent '{name}'. Choose {}. Replace pi with pi-rpc and move Pi settings to [pi_rpc]. Remove Kimi and custom command adapters.",
                    BUILTIN_AGENTS.join(", ")
                )));
            }
        }
        if self.pi_rpc.prompt.is_some() || self.pi_rpc.output_format.is_some() {
            return Err(BotError::Config(
                "[pi_rpc] remove prompt and output_format. The pi-rpc agent uses RPC for input and output.".into(),
            ));
        }
        if self.pi_rpc.args.iter().any(|arg| {
            matches!(arg.as_str(), "--print" | "-p" | "--mode") || arg.starts_with("--mode=")
        }) {
            return Err(BotError::Config(
                "[pi_rpc] remove --print, -p and --mode from args. The pi-rpc agent sets --mode rpc.".into(),
            ));
        }
        for (name, cfg) in &self.agents.overrides {
            if name == "pi-rpc" {
                return Err(BotError::Config(
                    "configure pi-rpc in [pi_rpc] instead of [agents.pi-rpc]".into(),
                ));
            }
            let args = cfg.args.as_deref().unwrap_or_default();
            if cfg.prompt.is_some()
                || cfg.output_format.is_some()
                || (!args.is_empty() && (name != "codex" || codex_app_server_args(args).is_none()))
            {
                return Err(BotError::Config(format!(
                    "[agents.{name}] remove one-shot prompt, output_format and args settings. Only Codex provider and catalog -c overrides are supported."
                )));
            }
        }
        Ok(())
    }

    fn apply_defaults(&mut self) {
        if self.bind.is_empty() {
            self.bind = "0.0.0.0:8080".to_owned();
        }
        if self.mention.is_empty() {
            self.mention = "@agent".to_owned();
        }
        self.policy.ensure_defaults();
        self.workspace.ensure_defaults();
        self.executor.ensure_defaults();
        self.session.ensure_defaults();
        self.capacity.ensure_defaults();
        if self.pi_rpc.command.is_empty() {
            self.pi_rpc.command = "pi".to_owned();
        }
        if self.poller.interval_secs == 0 {
            self.poller.interval_secs = 15;
        }
        if self.poller.discover_interval_secs == 0 {
            self.poller.discover_interval_secs = 300;
        }
        if self.poller.page_limit == 0 {
            self.poller.page_limit = 50;
        }
        if self.pet.timeout_secs == 0 {
            self.pet.timeout_secs = 5;
        }
        if self.pet.ttl_seconds == 0 {
            self.pet.ttl_seconds = 30;
        }
    }

    pub(crate) fn apply_env(&mut self) {
        if let Ok(v) = std::env::var("FORGE_BOT_ADMIN_TOKEN") {
            self.admin_token = Some(v);
        }
        if let Ok(v) = std::env::var("FORGE_BOT_BIND") {
            self.bind = v;
        }
        if let Ok(v) = std::env::var("FORGE_BOT_MENTION") {
            self.mention = v;
        }
        if let Ok(v) = std::env::var("FORGE_BOT_MAX_CONCURRENCY")
            && let Ok(n) = v.parse()
        {
            self.session.workers = n;
        }
        if let Ok(v) = std::env::var("FORGE_BOT_WORKSPACE_ROOT") {
            self.workspace.root = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("FORGE_BOT_SESSION_DIR") {
            self.session.dir = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("FORGE_BOT_PET_URL") {
            self.pet.url = v;
        }
        if let Ok(v) = std::env::var("FORGE_BOT_PET_TOKEN") {
            self.pet.token = Some(v);
        }

        if let Some(forgejo) = self.forges.forgejo.as_mut() {
            if let Ok(v) = std::env::var("FORGEJO_WEBHOOK_SECRET") {
                forgejo.webhook_secret = Some(v);
            }
            if let Ok(v) = std::env::var("FORGEJO_TOKEN") {
                forgejo.token = Some(v);
            }
            if let Ok(v) = std::env::var("FORGEJO_BASE_URL") {
                forgejo.base_url = v;
            }
            if let Ok(v) = std::env::var("FORGEJO_BOT_USERNAME") {
                forgejo.bot_username = Some(v);
            }
        }
    }

    /// Resolve the trigger string to its canonical form.
    pub fn trigger(&self) -> &str {
        self.mention.trim()
    }

    /// Effective forge login for a configured user.
    ///
    /// A non-default user's login is its table key. The default user logs in
    /// as the configured `forgejo.bot_username`, falling back to its table key
    /// when that is unset or blank.
    pub fn effective_login(&self, user_id: &str, role: UserRole) -> String {
        match role {
            UserRole::Default => self
                .forges
                .forgejo
                .as_ref()
                .and_then(|forgejo| forgejo.bot_username.as_deref())
                .map(str::trim)
                .filter(|login| !login.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| user_id.to_owned()),
            UserRole::Reviewer
            | UserRole::Planner
            | UserRole::Orchestrator
            | UserRole::Navigator
            | UserRole::Human => user_id.to_owned(),
        }
    }

    /// Every effective agent login for the configured explicit users.
    ///
    /// Used to extend the policy's ignore set so no agent user reacts to
    /// another one's comments. Human recipients are not agents: they must be
    /// able to mention an agent, so they are deliberately not ignored.
    pub fn effective_logins(&self) -> Vec<String> {
        self.users
            .iter()
            .filter(|(_, user)| user.role != UserRole::Human)
            .map(|(id, user)| self.effective_login(id, user.role))
            .collect()
    }

    /// Credentials exposed to agents for the given forge. A generic
    /// `FORGE_URL` / `FORGE_TOKEN` pair is always included so agents can be
    /// forge agnostic.
    ///
    /// `token` is the already resolved Forgejo/Gitea credential for this user.
    /// `None` means no credential; inheritance is resolved by `UserRuntime`.
    pub fn credentials_for(
        &self,
        forge: crate::location::ForgeKind,
        token: Option<&str>,
    ) -> Vec<(String, String)> {
        use crate::location::ForgeKind;

        let mut creds: Vec<(String, String)> = Vec::new();
        match forge {
            ForgeKind::Forgejo | ForgeKind::Gitea => {
                if let Some(cfg) = &self.forges.forgejo {
                    creds.push(("FORGEJO_URL".into(), cfg.base_url.clone()));
                    if let Some(token) = token {
                        creds.push(("FORGEJO_TOKEN".into(), token.to_owned()));
                        creds.push(("GITEA_TOKEN".into(), token.to_owned()));
                    }
                }
            }
            ForgeKind::GitHub => {
                if let Some(cfg) = &self.forges.github {
                    creds.push(("GITHUB_URL".into(), cfg.base_url.clone()));
                    if let Some(token) = &cfg.token {
                        creds.push(("GITHUB_TOKEN".into(), token.clone()));
                        creds.push(("GH_TOKEN".into(), token.clone()));
                    }
                }
            }
            ForgeKind::GitLab => {
                if let Some(cfg) = &self.forges.gitlab {
                    creds.push(("GITLAB_URL".into(), cfg.base_url.clone()));
                    if let Some(token) = &cfg.token {
                        creds.push(("GITLAB_TOKEN".into(), token.clone()));
                    }
                }
            }
            ForgeKind::Unknown => {}
        }

        if let Some((url, token)) = self.generic_credentials(forge, token) {
            creds.push(("FORGE_URL".into(), url));
            creds.push(("FORGE_TOKEN".into(), token));
        }

        creds
    }

    fn generic_credentials(
        &self,
        forge: crate::location::ForgeKind,
        token: Option<&str>,
    ) -> Option<(String, String)> {
        use crate::location::ForgeKind;
        match forge {
            ForgeKind::Forgejo | ForgeKind::Gitea => self
                .forges
                .forgejo
                .as_ref()
                .and_then(|c| token.map(|t| (c.base_url.clone(), t.to_owned()))),
            ForgeKind::GitHub => self
                .forges
                .github
                .as_ref()
                .and_then(|c| c.token.clone().map(|t| (c.base_url.clone(), t))),
            ForgeKind::GitLab => self
                .forges
                .gitlab
                .as_ref()
                .and_then(|c| c.token.clone().map(|t| (c.base_url.clone(), t))),
            ForgeKind::Unknown => None,
        }
    }
}

/// Per-user identity configuration for explicit multi-user mode.
///
/// The table key is the stable persisted `user_id`; it also derives the
/// Forgejo login of a non-default user. The real Linux account an agent runs
/// as is a separate, required field ([`Self::host_user`]) so the logical
/// identity never doubles as a privileged account name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserConfig {
    /// Role of the user. Exactly one configured user must be the default.
    pub role: UserRole,
    /// Real, non-root Linux account the agent runs as. Required for agent
    /// roles; a `human` has no Linux account and may omit it.
    #[serde(default)]
    pub host_user: String,
    /// Optional registered adapter. When omitted the existing selection and
    /// fallback rules apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Forge token used for this user's agent environment, gateway replies,
    /// polling and workspace access. The default user falls back to the global
    /// `[forgejo].token`; every other user must set its own so a `@reviewer`
    /// run acts as that account instead of the default bot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Optional model ID for this user, applied to the spawned agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
}

/// The role an explicit agent user plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    /// The primary account for implementation and Forgejo API access.
    Default,
    /// Posts an implementation plan and hands it to the default account.
    Planner,
    /// Delegates complete outcomes and verifies the integrated result.
    Orchestrator,
    /// Runs research rounds and waits for verified delivery on a separate work issue.
    Navigator,
    /// Reviews pull requests and reports findings.
    Reviewer,
    /// A human recipient, not an agent. It never runs a process; an agent
    /// mentions it when human action (a privilege request, an account
    /// registration, ...) is required, and forge-bot notifies the web page.
    Human,
}

impl UserRole {
    /// Whether this role runs an agent. Humans are notification recipients
    /// only, so they are excluded from routing and from the ignored logins.
    pub fn is_agent(self) -> bool {
        !matches!(self, UserRole::Human)
    }
}

impl UserConfig {
    /// Check the naming and account rules that do not need the rest of the
    /// configuration. `user_id` is the table key.
    pub fn validate_name_and_account(&self, user_id: &str) -> Result<()> {
        if !is_valid_user_identifier(user_id) {
            return Err(BotError::Config(format!(
                "user id `{user_id}` is invalid: expected ASCII [A-Za-z0-9][A-Za-z0-9_-]*"
            )));
        }
        let account = self.host_user.trim();
        if account.is_empty() {
            // Only a human recipient may omit the Linux account; every agent
            // role must run as a real, non-root account.
            if self.role.is_agent() {
                return Err(BotError::Config(format!(
                    "user `{user_id}` has an empty host_user"
                )));
            }
        } else {
            if account == "root" || account == "0" {
                return Err(BotError::Config(format!(
                    "user `{user_id}` must not run as root"
                )));
            }
            if !is_valid_user_identifier(account) {
                return Err(BotError::Config(format!(
                    "user `{user_id}` has an invalid host_user `{account}`"
                )));
            }
        }
        if let Some(agent) = &self.agent
            && (agent.trim().is_empty() || !is_valid_user_identifier(agent))
        {
            return Err(BotError::Config(format!(
                "user `{user_id}` has an invalid agent `{agent}`"
            )));
        }
        if let Some(model) = &self.agent_model
            && model.trim().is_empty()
        {
            return Err(BotError::Config(format!(
                "user `{user_id}` has a blank agent_model"
            )));
        }
        if let Some(token) = &self.token
            && token.trim().is_empty()
        {
            return Err(BotError::Config(format!(
                "user `{user_id}` has a blank token"
            )));
        }
        Ok(())
    }
}

/// Whether `value` is a supported explicit identifier: an ASCII letter or
/// digit followed by ASCII letters, digits, `_` or `-`.
///
/// This is a deliberately narrower subset than Forgejo's full naming grammar.
/// Supporting only identifiers that are also safe path components keeps
/// workspace and state namespaces unambiguous.
pub fn is_valid_user_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Per-forge adapter configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Forges {
    pub forgejo: Option<ForgejoConfig>,
    pub github: Option<GithubConfig>,
    pub gitlab: Option<GitlabConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ForgejoConfig {
    /// Base URL of the Forgejo instance, e.g. `https://forge.example.com`.
    pub base_url: String,
    /// Public web URL used for user-facing links when it differs from
    /// `base_url` (for example when API traffic goes over loopback). Defaults
    /// to `base_url` when unset.
    pub web_url: Option<String>,
    /// Shared secret configured on the webhook.
    pub webhook_secret: Option<String>,
    /// Token used by the bot to post comments / clone repositories.
    pub token: Option<String>,
    /// Username of the bot, used to ignore its own comments.
    pub bot_username: Option<String>,
}

impl Default for ForgejoConfig {
    fn default() -> Self {
        Self {
            base_url: "http://localhost:3000".to_owned(),
            web_url: None,
            webhook_secret: None,
            token: None,
            bot_username: None,
        }
    }
}

impl ForgejoConfig {
    /// Web base used for links shown to users, falling back to [`Self::base_url`].
    pub fn web_base(&self) -> &str {
        self.web_url.as_deref().unwrap_or(&self.base_url)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GithubConfig {
    pub base_url: String,
    pub webhook_secret: Option<String>,
    pub token: Option<String>,
    pub bot_username: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitlabConfig {
    pub base_url: String,
    pub webhook_secret: Option<String>,
    pub token: Option<String>,
    pub bot_username: Option<String>,
}

/// Who is allowed to trigger the bot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct PolicyConfig {
    /// Allow mentions from any user and repository for local debugging.
    /// Does not grant permission for automatic PR work.
    pub allow_all: bool,
    pub allowed_users: Vec<String>,
    pub allowed_repos: Vec<String>,
    /// Ignored authors cannot trigger mentions or automatic PR work.
    pub ignored_users: Vec<String>,
}

impl PolicyConfig {
    fn ensure_defaults(&mut self) {
        if !self.allow_all && self.allowed_users.is_empty() && self.allowed_repos.is_empty() {
            tracing::warn!(
                "policy: only configured agents can mention peers. Set allowed_users or allowed_repos to allow human requests"
            );
        }
    }
}

/// Where agents get a checkout of the repository.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    /// Prepare a Git checkout before invoking an agent.
    pub enabled: bool,
    /// Checkout root for a run without a `host_user`; an explicit
    /// `[users.*]` run ignores it and checks out directly in its `host_user`'s
    /// home.
    pub root: PathBuf,
    /// Reuse a workspace for the same repository number across turns.
    pub reuse: bool,
    /// Delete idle managed worktrees in agent homes and legacy checkouts
    /// under `root` after this many seconds. Zero disables cleanup.
    pub retention_secs: u64,
    /// Git author used for agent commits.
    pub git_author_name: String,
    pub git_author_email: String,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            root: PathBuf::from("/tmp/forge-bot-workspaces"),
            reuse: true,
            retention_secs: 7 * 24 * 60 * 60,
            git_author_name: "forge-bot".to_owned(),
            git_author_email: "forge-bot@localhost".to_owned(),
        }
    }
}

impl WorkspaceConfig {
    fn ensure_defaults(&mut self) {
        if self.root.as_os_str().is_empty() {
            self.root = PathBuf::from("/tmp/forge-bot-workspaces");
        }
        if self.git_author_name.is_empty() {
            self.git_author_name = "forge-bot".to_owned();
        }
        if self.git_author_email.is_empty() {
            self.git_author_email = "forge-bot@localhost".to_owned();
        }
    }
}

/// Process execution / account isolation.
///
/// The executor is the single choke point through which agent CLIs, the
/// persistent `pi-rpc` pool, and workspace `git` commands are started. Every
/// run belongs to a configured `[users.*].host_user`: the child is forked
/// natively, moved into a per-run cgroup and dropped to that Linux account
/// before `exec`, with no external helper. There is no single-account mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ExecutorConfig {
    /// cgroup v2 root under which per-user and per-run cgroups are created.
    /// The gateway must be able to create directories here (root, or a
    /// delegated subtree). Defaults to `/sys/fs/cgroup/forge-bot`.
    pub cgroup_root: PathBuf,
    /// `passwd` file used to resolve and validate `[users.*].host_user`.
    /// Overridable so tests (and unusual host layouts) can supply a fixture.
    pub passwd_file: PathBuf,
    /// Age required for agent-owned entries in shared /tmp. Zero disables
    /// this sweep independently of private scratch and workspace cleanup.
    pub tmp_retention_secs: u64,
    /// Internal test hook: run directly without cgroup isolation or a
    /// privilege drop. It is never read from configuration; unit tests that
    /// spawn fake CLIs without root set it. Production executors always have
    /// a `host_user` and never set this.
    #[serde(skip)]
    pub(crate) direct: bool,
}

impl Default for ExecutorConfig {
    fn default() -> Self {
        Self {
            cgroup_root: PathBuf::from("/sys/fs/cgroup/forge-bot"),
            passwd_file: PathBuf::from("/etc/passwd"),
            tmp_retention_secs: 7 * 24 * 60 * 60,
            direct: false,
        }
    }
}

impl ExecutorConfig {
    fn ensure_defaults(&mut self) {
        if self.cgroup_root.as_os_str().is_empty() {
            self.cgroup_root = PathBuf::from("/sys/fs/cgroup/forge-bot");
        }
        if self.passwd_file.as_os_str().is_empty() {
            self.passwd_file = PathBuf::from("/etc/passwd");
        }
    }

    /// Internal test hook: make the executor spawn directly without cgroup
    /// isolation or a privilege drop, so integration tests can run fake CLIs
    /// without root. Not for production use.
    #[doc(hidden)]
    pub fn set_direct_for_tests(&mut self) {
        self.direct = true;
    }
}

/// Whether the gateway should post a comment back to the forge.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplyConfig {
    /// Post a short acknowledgement when a job starts, edited in place as
    /// fallbacks occur so a job keeps one status comment.
    pub ack: bool,
    /// Post a result comment when a job finishes. Disabled by default because
    /// agents normally reply themselves; enable it when they do not.
    pub result: bool,
}

impl Default for ReplyConfig {
    fn default() -> Self {
        Self {
            ack: true,
            result: false,
        }
    }
}

/// Job queue and session persistence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionConfig {
    /// Directory holding the embedded SQLite database (`forge-bot.db`).
    pub dir: PathBuf,
    /// Maximum number of agent runs that may be in flight at once. A worker
    /// slot is held for the whole job (workspace preparation, agent run and
    /// reply), so this also bounds concurrent workspace preparation. Because a
    /// conversation always runs at most one agent at a time, it is likewise
    /// the number of different conversations that can run in parallel, and the
    /// single global cap shared by every adapter.
    pub workers: usize,
    /// Maximum size of the in-memory job queue.
    pub queue_capacity: usize,
    /// Requeue persisted (unfinished) jobs on startup.
    pub recover: bool,
    /// Quiet period after work settles or an automatic reminder is confirmed.
    /// Zero disables the idle check.
    pub idle_timeout_secs: u64,
    /// Maximum confirmed reminders before one best-effort pet warning.
    pub idle_mention_limit: u32,
    /// How long an idle thread keeps its status and run history. A thread
    /// untouched for longer loses its history. A thread with a run in flight or a
    /// mention waiting is never evicted. `0` disables eviction and keeps every
    /// thread forever.
    pub retention_secs: u64,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("/tmp/forge-bot-state"),
            workers: 16,
            queue_capacity: 256,
            recover: true,
            idle_timeout_secs: 60,
            idle_mention_limit: 3,
            // Seven days: long enough that a quiet thread still shows up in
            // the status page, short enough that an always-on bot does not
            // accumulate status forever.
            retention_secs: 7 * 24 * 60 * 60,
        }
    }
}

impl SessionConfig {
    fn ensure_defaults(&mut self) {
        if self.dir.as_os_str().is_empty() {
            self.dir = PathBuf::from("/tmp/forge-bot-state");
        }
        if self.workers == 0 {
            self.workers = 1;
        }
        if self.queue_capacity == 0 {
            self.queue_capacity = 256;
        }
    }
}

/// Configuration for each agent adapter, keyed by adapter name.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfigs {
    /// Per-agent overrides. Flattened so `[agents.codex]` works in TOML.
    #[serde(flatten)]
    pub overrides: BTreeMap<String, AgentConfig>,
}

impl AgentConfigs {
    pub fn get(&self, name: &str) -> Option<&AgentConfig> {
        self.overrides.get(name)
    }
}

/// How to launch one agent adapter.
///
/// All fields are optional so that a partial override (for example only the
/// command) keeps the adapter's sensible defaults for the rest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Whether the adapter is registered. Defaults to true.
    pub enabled: Option<bool>,
    pub command: Option<String>,
    /// Codex provider and catalog overrides.
    pub args: Option<Vec<String>>,
    /// Retained only to diagnose obsolete one-shot settings.
    pub prompt: Option<String>,
    pub output_format: Option<String>,
    /// Wall-clock limit in seconds; `0` disables it so the agent runs to
    /// completion instead of being killed when a timer expires.
    pub timeout_secs: Option<u64>,
    /// Extra environment variables for the process.
    pub env: BTreeMap<String, String>,
    /// Whether the agent runs with an unrestricted sandbox. Recorded for
    /// operators and forwarded to adapters that understand it.
    pub dangerously_skip_permissions: Option<bool>,
}

/// Default cooldown before a capacity-limited agent is retried: five hours.
///
/// Agent quota windows (Codex weekly limits, Anthropic 5-hour sessions, ...)
/// typically reset on a multi-hour cadence, so retrying sooner mostly just
/// burns another failed run.
pub const DEFAULT_CAPACITY_COOLDOWN_SECS: u64 = 5 * 60 * 60;

/// How the dispatcher reacts when an agent fails.
///
/// When `fallback` is enabled, any failed run is handed to the next available
/// agent instead of leaving the thread unanswered; a failure whose output
/// looks like a quota, rate-limit or capacity/overload message (see
/// [`crate::agent::capacity`]) additionally marks that agent as unavailable for
/// the reported retry window or the configured fallback. Ordinary failures do
/// not disable the agent. If no agent is available the bot replies
/// `No available agent`, and a run that failed for
/// any other reason is reported with its error.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CapacityConfig {
    /// Automatically try another available agent after an eligible failure.
    /// Defaults to true. Disabling fallback keeps cooldown tracking active.
    pub fallback: bool,
    /// Fallback when a capacity response has no usable retry interval, and
    /// the window used when an agent cannot be started. Defaults to five hours.
    pub cooldown_secs: u64,
    /// Short retry window for explicit model/server overload without a retry hint.
    pub overload_cooldown_secs: u64,
    /// Extra, case-insensitive substrings that count as a capacity message, in
    /// addition to the built-in markers.
    pub markers: Vec<String>,
}

impl Default for CapacityConfig {
    fn default() -> Self {
        Self {
            fallback: true,
            cooldown_secs: DEFAULT_CAPACITY_COOLDOWN_SECS,
            overload_cooldown_secs: 60,
            markers: Vec::new(),
        }
    }
}

impl CapacityConfig {
    fn ensure_defaults(&mut self) {
        if self.cooldown_secs == 0 {
            self.cooldown_secs = DEFAULT_CAPACITY_COOLDOWN_SECS;
        }
    }
}

/// Configuration for the long-lived Pi RPC agent pool.
///
/// `pi-rpc` keeps `pi --mode rpc`
/// subprocesses alive and reuses them for subsequent requests. When every
/// agent in the pool is busy (or the pool is empty) a new one is spawned.
///
/// The pool is not configured separately: `[session] workers` is the single
/// total count of agents and bounds the pool too. No other count limit is
/// applied here.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PiRpcConfig {
    /// The `pi` executable to run.
    pub command: String,
    /// Extra arguments appended after `--mode rpc` (and the flags below).
    pub args: Vec<String>,
    /// Kill an unused agent after this many seconds.
    pub idle_ttl_secs: u64,
    /// Wall-clock limit for a single request, in seconds. `0` disables the
    /// limit entirely, so an agent runs until it settles or its process exits;
    /// the gateway never kills a working agent just because a timer expired.
    pub timeout_secs: u64,
    /// Pass `--approve` so project-local files are trusted.
    #[serde(alias = "dangerously_skip_permissions")]
    pub approve: bool,
    /// Retained only to diagnose obsolete one-shot settings.
    pub prompt: Option<String>,
    pub output_format: Option<String>,
    /// Disable pi's session persistence (`--no-session`).
    pub no_session: bool,
    /// Keep one backend session per conversation.
    ///
    /// Sharing is limited to compatible clients in the same mount.
    /// Navigator tasks always use separate sessions.
    pub session_per_conversation: bool,
    /// Extra environment variables for the spawned agents.
    pub env: BTreeMap<String, String>,
}

impl Default for PiRpcConfig {
    fn default() -> Self {
        Self {
            command: "pi".to_owned(),
            args: Vec::new(),
            idle_ttl_secs: 900,
            timeout_secs: 0,
            approve: true,
            prompt: None,
            output_format: None,
            // Persist the backend session so an evicted/restarted process can
            // resume the same conversation instead of cold-starting.
            no_session: false,
            // Start the conversation's own session before prompting instead of
            // letting a reused process inherit another conversation's context.
            session_per_conversation: true,
            env: BTreeMap::new(),
        }
    }
}

/// Options for the `/notifications` page.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsConfig {
    /// Selected browser transport; errors do not select another transport.
    pub transport: NotificationTransport,
    /// Stable P-256 PEM private key. Required to enable Web Push delivery.
    pub vapid_private_key_path: Option<PathBuf>,
    /// VAPID contact URI (mailto: or HTTPS).
    pub vapid_subject: Option<String>,
    /// Exact trusted push-service hosts; prevents arbitrary outbound requests.
    pub push_hosts: Vec<String>,
    /// Optional path to a CA certificate offered as a download on the
    /// notification page (served at `/notifications/ca.crt`). Set this when
    /// the page is served behind a private CA that a mobile device must trust
    /// before it will register the notification service worker.
    pub ca_cert_path: Option<PathBuf>,
}

/// Browser notification transport.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NotificationTransport {
    #[default]
    WebPush,
    Polling,
}

/// Options for the optional desktop pet alert transport.
///
/// The pet is a separate local service with a small loopback HTTP API. An
/// empty `url` disables the integration, so existing deployments are unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PetConfig {
    /// Base URL of the pet alert API, for example `http://127.0.0.1:47831`.
    /// The full `.../v1/alerts` endpoint is also accepted.
    pub url: String,
    /// Optional bearer token sent as `Authorization: Bearer <token>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Abort a delivery attempt after this many seconds.
    pub timeout_secs: u64,
    /// How long the pet displays each alert.
    pub ttl_seconds: u64,
    /// Alert when an agent run finishes or fails.
    ///
    /// Disabled by default so routine thread completions do not notify; enable
    /// it explicitly to receive run alerts.
    pub notify_runs: bool,
    /// Alert when an agent mentions a configured human for help.
    ///
    /// Enabled by default: calling a human is the alert that needs attention.
    pub notify_humans: bool,
}

impl Default for PetConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            token: None,
            timeout_secs: 5,
            ttl_seconds: 30,
            notify_runs: false,
            notify_humans: true,
        }
    }
}

/// Configuration for the polling ingester.
///
/// Forge webhooks are the preferred trigger, but a bot account that is only a
/// repository collaborator cannot create them. Polling reuses the same
/// pipeline with nothing more than a read token.
///
/// When `repositories` is empty the poller discovers every repository visible
/// to the token (via `/repos/search`) and refreshes that list every
/// `discover_interval_secs`, so newly created repositories are picked up
/// automatically. Set `repositories` to an explicit `owner/repo` list to
/// restrict polling instead.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PollerConfig {
    pub enabled: bool,
    /// Seconds between polls.
    pub interval_secs: u64,
    /// Explicit repositories to watch; empty means "all visible repositories".
    pub repositories: Vec<String>,
    /// How often to refresh the discovered repository list.
    pub discover_interval_secs: u64,
    /// How far back to look for a repository the first time it is seen.
    pub lookback_secs: u64,
    /// Page size for the comments, PR discovery, reviews and repository search endpoints.
    pub page_limit: usize,
}

impl Default for PollerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: 15,
            repositories: Vec::new(),
            discover_interval_secs: 300,
            lookback_secs: 3600,
            page_limit: 50,
        }
    }
}

/// Expand a leading `~` in a path into `$HOME`.
pub fn expand_tilde(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = dirs_home() {
            return home.join(rest);
        }
    } else if s == "~"
        && let Some(home) = dirs_home()
    {
        return home;
    }
    path.to_path_buf()
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_serving_requires_nonempty_secrets_for_each_configured_forge() {
        assert!(Config::default().validate_webhook_secrets().is_ok());
        for secret in [None, Some(String::new()), Some("secret".into())] {
            let mut config = Config::default();
            config.forges.forgejo = Some(ForgejoConfig {
                webhook_secret: secret.clone(),
                ..Default::default()
            });
            assert_eq!(
                config.validate_webhook_secrets().is_ok(),
                secret.as_ref().is_some_and(|s| !s.is_empty())
            );
            config.forges.forgejo = None;
            config.forges.github = Some(GithubConfig {
                webhook_secret: secret.clone(),
                ..Default::default()
            });
            assert_eq!(
                config.validate_webhook_secrets().is_ok(),
                secret.as_ref().is_some_and(|s| !s.is_empty())
            );
            config.forges.github = None;
            config.forges.gitlab = Some(GitlabConfig {
                webhook_secret: secret.clone(),
                ..Default::default()
            });
            assert_eq!(
                config.validate_webhook_secrets().is_ok(),
                secret.as_ref().is_some_and(|s| !s.is_empty())
            );
        }
    }

    #[test]
    fn defaults_are_sane() {
        let config = Config::default();
        let mut config = config;
        config.apply_defaults();
        assert_eq!(config.bind, "0.0.0.0:8080");
        assert_eq!(config.mention, "@agent");
        assert!(config.agent_sequence.is_empty());
        assert_eq!(config.session.workers, 16);
        assert_eq!(config.session.retention_secs, 7 * 24 * 60 * 60);
        assert!(config.workspace.enabled);
        assert!(config.reply.ack);
        assert!(!config.reply.result);
    }

    #[test]
    fn result_reply_can_be_enabled_explicitly() {
        let config: Config = toml::from_str("[reply]\nresult = true\n").unwrap();
        assert!(config.reply.result);
    }

    #[test]
    fn parses_notifications_ca_cert_path() {
        let config: Config =
            toml::from_str("[notifications]\nca_cert_path = \"/etc/ssl/certs/ca.pem\"\n").unwrap();
        assert_eq!(
            config.notifications.ca_cert_path,
            Some(PathBuf::from("/etc/ssl/certs/ca.pem"))
        );
        assert!(Config::default().notifications.ca_cert_path.is_none());
    }

    #[test]
    fn parses_pet_alert_options() {
        let config: Config = toml::from_str(
            r#"
[pet]
url = "http://127.0.0.1:47831"
token = "secret"
timeout_secs = 9
ttl_seconds = 60
notify_runs = false
notify_humans = true
"#,
        )
        .unwrap();
        assert_eq!(config.pet.url, "http://127.0.0.1:47831");
        assert_eq!(config.pet.token.as_deref(), Some("secret"));
        assert_eq!(config.pet.timeout_secs, 9);
        assert_eq!(config.pet.ttl_seconds, 60);
        assert!(!config.pet.notify_runs);
        assert!(config.pet.notify_humans);

        let default = Config::default().pet;
        assert!(default.url.is_empty());
        assert_eq!(default.timeout_secs, 5);
        assert_eq!(default.ttl_seconds, 30);
        // Only a call to a human notifies by default; routine run completion
        // alerts are opt-in.
        assert!(!default.notify_runs);
        assert!(default.notify_humans);
    }

    #[test]
    fn parses_executor_section() {
        let raw = r#"
[executor]
cgroup_root = "/sys/fs/cgroup/forge-bot"
passwd_file = "/etc/passwd"
"#;
        let config: Config = toml::from_str(raw).unwrap();
        assert_eq!(
            config.executor.cgroup_root,
            PathBuf::from("/sys/fs/cgroup/forge-bot")
        );
        assert_eq!(config.executor.passwd_file, PathBuf::from("/etc/passwd"));

        // The defaults point at the cgroup v2 root and `/etc/passwd`.
        let default = Config::default().executor;
        assert_eq!(
            default.cgroup_root,
            PathBuf::from("/sys/fs/cgroup/forge-bot")
        );
        assert_eq!(default.passwd_file, PathBuf::from("/etc/passwd"));
    }

    #[test]
    fn parses_explicit_user_model() {
        let raw = r#"
[users.reviewer]
role = "reviewer"
host_user = "reviewer"
agent_model = "gpt-fast"
"#;
        let config: Config = toml::from_str(raw).unwrap();
        assert_eq!(
            config.users.get("reviewer").unwrap().agent_model.as_deref(),
            Some("gpt-fast")
        );
    }

    #[test]
    fn effective_logins_follow_the_derivation_rules() {
        let raw = r#"
[forgejo]
bot_username = "legacy-bot"

[users.primary]
role = "default"
host_user = "agent"

[users.reviewer]
role = "reviewer"
host_user = "reviewer"
"#;
        let config: Config = toml::from_str(raw).unwrap();
        let mut logins = config.effective_logins();
        logins.sort();
        assert_eq!(logins, vec!["legacy-bot".to_owned(), "reviewer".to_owned()]);
    }

    #[test]
    fn parses_human_role_without_a_linux_account() {
        let raw = r#"
[forgejo]
bot_username = "legacy-bot"

[users.primary]
role = "default"
host_user = "agent"

[users.alice]
role = "human"
"#;
        let config: Config = toml::from_str(raw).unwrap();
        let human = config.users.get("alice").unwrap();
        assert_eq!(human.role, UserRole::Human);
        assert!(human.host_user.is_empty());
        human.validate_name_and_account("alice").unwrap();
        assert!(!human.role.is_agent());
        // Humans are recipients, not bot logins, so they are never ignored.
        assert_eq!(config.effective_logins(), vec!["legacy-bot".to_owned()]);
    }

    #[test]
    fn rejects_an_agent_role_without_a_linux_account() {
        let raw = r#"
[users.primary]
role = "default"
"#;
        let config: Config = toml::from_str(raw).unwrap();
        let error = config
            .users
            .get("primary")
            .unwrap()
            .validate_name_and_account("primary")
            .unwrap_err();
        assert!(error.to_string().contains("empty host_user"));
    }

    #[test]
    fn session_retention_is_configurable() {
        let config: Config = toml::from_str("[session]\nretention_secs = 120\n").unwrap();
        assert_eq!(config.session.retention_secs, 120);
    }

    #[test]
    fn tmp_retention_is_independent_of_workspace_retention() {
        assert_eq!(Config::default().executor.tmp_retention_secs, 604800);
        for secs in [0, 120] {
            let config: Config =
                toml::from_str(&format!("[executor]\ntmp_retention_secs = {secs}")).unwrap();
            assert_eq!(config.executor.tmp_retention_secs, secs);
            assert_eq!(config.workspace.retention_secs, 604800);
        }
    }

    #[test]
    fn workspace_retention_defaults_to_seven_days_and_can_be_disabled() {
        assert_eq!(Config::default().workspace.retention_secs, 7 * 24 * 60 * 60);
        let config: Config = toml::from_str("[workspace]\nretention_secs = 0\n").unwrap();
        assert_eq!(config.workspace.retention_secs, 0);
    }

    #[test]
    fn parses_agent_sequence() {
        let config: Config =
            toml::from_str("agent_sequence = [\"pi-rpc\", \"codex\", \"claude\"]\n").unwrap();
        assert_eq!(config.agent_sequence, ["pi-rpc", "codex", "claude"]);
    }

    #[test]
    fn parses_toml() {
        let raw = r#"
bind = "127.0.0.1:9000"
mention = "@bot"
agent_sequence = ["pi-rpc", "codex"]

[forgejo]
base_url = "https://forge.example.com"
webhook_secret = "s3cret"
token = "tok"
bot_username = "botty"

[policy]
allowed_users = ["alice"]

[capacity]
fallback = false
cooldown_secs = 120
markers = ["no tokens left"]

[agents.codex]
command = "codex"
timeout_secs = 60
"#;
        let config: Config = toml::from_str(raw).unwrap();
        assert_eq!(config.bind, "127.0.0.1:9000");
        assert_eq!(config.mention, "@bot");
        assert_eq!(config.agent_sequence, ["pi-rpc", "codex"]);
        let forgejo = config.forges.forgejo.unwrap();
        assert_eq!(forgejo.base_url, "https://forge.example.com");
        assert_eq!(config.agents.get("codex").unwrap().timeout_secs, Some(60));
        assert!(!config.capacity.fallback);
        assert_eq!(config.capacity.cooldown_secs, 120);
        assert_eq!(config.capacity.markers, vec!["no tokens left".to_owned()]);
    }

    #[test]
    fn parses_agent_enabled_flag() {
        let config: Config = toml::from_str("[agents.agy]\nenabled = true\n").unwrap();
        assert_eq!(config.agents.get("agy").unwrap().enabled, Some(true));
    }

    #[test]
    fn rejects_removed_backends_and_legacy_flags_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for raw in [
            r#"agent_sequence = ["pi"]"#,
            r#"[users.worker]
role = "default"
agent = "kimi""#,
            r#"[pi_rpc]
args = ["--mode=text"]"#,
            r#"[pi_rpc]
args = ["--print"]"#,
            r#"[pi_rpc]
prompt = "arg""#,
            r#"[pi_rpc]
output_format = "json""#,
            r#"[agents.kimi]"#,
            r#"[agents.custom]
command = "cat""#,
            r#"[agents.pi-rpc]"#,
            r#"[agents.codex]
args = ["exec"]"#,
            r#"[agents.agy]
output_format = "json""#,
            r#"[agents.claude]
prompt = "arg""#,
        ] {
            std::fs::write(&path, raw).unwrap();
            let err = Config::load(Some(&path)).unwrap_err();
            assert!(err.to_string().contains("agent"), "{raw}: {err}");
        }
    }

    #[test]
    fn keeps_one_session_per_conversation_by_default() {
        assert!(PiRpcConfig::default().session_per_conversation);

        let config: Config =
            toml::from_str("[pi_rpc]\nsession_per_conversation = false\n").unwrap();
        assert!(!config.pi_rpc.session_per_conversation);
    }

    #[test]
    fn removed_pi_rpc_max_agents_is_ignored() {
        // `[pi_rpc] max_agents` used to cap the pool separately. It is gone:
        // `[session] workers` is the single total agent count now, but an old
        // config that still carries the field must keep loading.
        let config: Config =
            toml::from_str("[session]\nworkers = 7\n\n[pi_rpc]\nmax_agents = 2\n").unwrap();
        assert_eq!(config.session.workers, 7);
        assert!(config.pi_rpc.session_per_conversation);
    }

    #[test]
    fn capacity_cooldown_defaults_to_five_hours() {
        assert_eq!(CapacityConfig::default().cooldown_secs, 5 * 60 * 60);
        assert_eq!(CapacityConfig::default().overload_cooldown_secs, 60);
        assert_eq!(
            DEFAULT_CAPACITY_COOLDOWN_SECS,
            5 * 60 * 60,
            "the documented default is five hours"
        );

        // An explicit zero is treated as "unset" and normalized to the default.
        let mut config = CapacityConfig {
            cooldown_secs: 0,
            ..Default::default()
        };
        config.ensure_defaults();
        assert_eq!(config.cooldown_secs, DEFAULT_CAPACITY_COOLDOWN_SECS);
    }

    #[test]
    fn accepts_quota_as_an_alias_for_capacity() {
        let raw = r#"
[quota]
fallback = true
cooldown_secs = 42
markers = ["overloaded"]
"#;
        let config: Config = toml::from_str(raw).unwrap();
        assert!(config.capacity.fallback);
        assert_eq!(config.capacity.cooldown_secs, 42);
        assert_eq!(config.capacity.markers, vec!["overloaded".to_owned()]);
    }

    #[test]
    fn expands_tilde() {
        assert_eq!(expand_tilde(Path::new("/abs/x")), PathBuf::from("/abs/x"));
        // `~/x` either expands against $HOME or is left untouched; in both
        // cases the final component is `x`.
        assert!(expand_tilde(Path::new("~/x")).ends_with("x"));
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn save_env(keys: &[&str]) -> Vec<(String, Option<std::ffi::OsString>)> {
        keys.iter()
            .map(|key| ((*key).to_owned(), std::env::var_os(key)))
            .collect()
    }

    fn restore_env(saved: &[(String, Option<std::ffi::OsString>)]) {
        for (key, value) in saved {
            // SAFETY: every caller holds `ENV_LOCK` while mutating the process
            // environment, so no concurrent test observes a partial update.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn expands_tilde_with_home_and_non_utf8() {
        let _guard = env_guard();
        let saved = save_env(&["HOME"]);
        unsafe { std::env::set_var("HOME", "/home/tester") };
        assert_eq!(
            expand_tilde(Path::new("~/x")),
            PathBuf::from("/home/tester/x")
        );
        assert_eq!(expand_tilde(Path::new("~")), PathBuf::from("/home/tester"));
        restore_env(&saved);

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let raw = std::ffi::OsStr::from_bytes(b"\xFF~");
            assert_eq!(expand_tilde(Path::new(raw)), PathBuf::from(raw));
        }
    }

    #[test]
    fn credentials_for_each_forge() {
        let mut config = Config::default();
        config.forges.forgejo = Some(ForgejoConfig {
            base_url: "http://forge.example.com".into(),
            token: Some("ft".into()),
            ..Default::default()
        });
        let creds = config.credentials_for(crate::location::ForgeKind::Forgejo, Some("ft"));
        assert!(creds.contains(&("FORGEJO_URL".into(), "http://forge.example.com".into())));
        assert!(creds.contains(&("FORGEJO_TOKEN".into(), "ft".into())));
        assert!(creds.contains(&("GITEA_TOKEN".into(), "ft".into())));
        assert!(creds.contains(&("FORGE_URL".into(), "http://forge.example.com".into())));
        assert!(creds.contains(&("FORGE_TOKEN".into(), "ft".into())));

        config.forges.github = Some(GithubConfig {
            base_url: "http://gh.example.com".into(),
            token: Some("gt".into()),
            ..Default::default()
        });
        let creds = config.credentials_for(crate::location::ForgeKind::GitHub, None);
        assert!(creds.contains(&("GITHUB_URL".into(), "http://gh.example.com".into())));
        assert!(creds.contains(&("GITHUB_TOKEN".into(), "gt".into())));
        assert!(creds.contains(&("GH_TOKEN".into(), "gt".into())));
        assert!(creds.contains(&("FORGE_TOKEN".into(), "gt".into())));

        config.forges.gitlab = Some(GitlabConfig {
            base_url: "http://gl.example.com".into(),
            token: Some("lt".into()),
            ..Default::default()
        });
        let creds = config.credentials_for(crate::location::ForgeKind::GitLab, None);
        assert!(creds.contains(&("GITLAB_URL".into(), "http://gl.example.com".into())));
        assert!(creds.contains(&("GITLAB_TOKEN".into(), "lt".into())));
        assert!(creds.contains(&("FORGE_TOKEN".into(), "lt".into())));

        // An unknown forge exposes no credentials at all.
        assert!(
            config
                .credentials_for(crate::location::ForgeKind::Unknown, None)
                .is_empty()
        );
    }

    #[test]
    fn per_user_token_overrides_the_global_forgejo_token() {
        let mut config = Config::default();
        config.forges.forgejo = Some(ForgejoConfig {
            base_url: "http://forge.example.com".into(),
            token: Some("global".into()),
            ..Default::default()
        });
        // A tokenless reviewer must not inherit global credentials.
        let none = config.credentials_for(crate::location::ForgeKind::Forgejo, None);
        assert!(
            !none
                .iter()
                .any(|(key, value)| key.ends_with("TOKEN") || value == "global")
        );
        // Default inheritance must be resolved by the caller.
        let global = config.credentials_for(crate::location::ForgeKind::Forgejo, Some("global"));
        assert!(global.contains(&("FORGEJO_TOKEN".into(), "global".into())));
        // A user token wins and the global value never leaks in.
        let reviewer =
            config.credentials_for(crate::location::ForgeKind::Forgejo, Some("reviewer-token"));
        assert!(reviewer.contains(&("FORGEJO_TOKEN".into(), "reviewer-token".into())));
        assert!(reviewer.contains(&("GITEA_TOKEN".into(), "reviewer-token".into())));
        assert!(!reviewer.iter().any(|(_, value)| value == "global"));
        assert!(reviewer.contains(&("FORGE_TOKEN".into(), "reviewer-token".into())));
    }

    #[test]
    fn credentials_without_a_token_are_url_only() {
        let mut config = Config::default();
        config.forges.forgejo = Some(ForgejoConfig {
            base_url: "http://forge.example.com".into(),
            token: None,
            ..Default::default()
        });
        let creds = config.credentials_for(crate::location::ForgeKind::Gitea, None);
        assert!(creds.contains(&("FORGEJO_URL".into(), "http://forge.example.com".into())));
        assert!(!creds.iter().any(|(key, _)| key == "FORGE_TOKEN"));
    }

    #[test]
    fn apply_defaults_fills_blank_fields() {
        let mut config = Config::default();
        config.bind.clear();
        config.mention.clear();
        config.pi_rpc.command.clear();
        config.poller.interval_secs = 0;
        config.poller.discover_interval_secs = 0;
        config.poller.page_limit = 0;
        config.workspace.root = PathBuf::new();
        config.workspace.git_author_name.clear();
        config.workspace.git_author_email.clear();
        config.session.dir = PathBuf::new();
        config.session.workers = 0;
        config.session.queue_capacity = 0;

        config.apply_defaults();

        assert_eq!(config.bind, "0.0.0.0:8080");
        assert_eq!(config.mention, "@agent");
        assert_eq!(config.pi_rpc.command, "pi");
        assert_eq!(config.poller.interval_secs, 15);
        assert_eq!(config.poller.discover_interval_secs, 300);
        assert_eq!(config.poller.page_limit, 50);
        assert_eq!(
            config.workspace.root,
            PathBuf::from("/tmp/forge-bot-workspaces")
        );
        assert_eq!(config.workspace.git_author_name, "forge-bot");
        assert_eq!(config.workspace.git_author_email, "forge-bot@localhost");
        assert_eq!(config.session.dir, PathBuf::from("/tmp/forge-bot-state"));
        assert_eq!(config.session.workers, 1);
        assert_eq!(config.session.queue_capacity, 256);
    }

    #[test]
    fn trigger_is_trimmed() {
        let config = Config {
            mention: "  @hey  ".into(),
            ..Default::default()
        };
        assert_eq!(config.trigger(), "@hey");
    }

    #[test]
    fn admin_authentication_is_explicitly_enabled_in_config() {
        assert!(!Config::default().auth);
        assert!(
            !toml::from_str::<Config>("admin_token = 'token'")
                .unwrap()
                .auth
        );
        assert!(!toml::from_str::<Config>("auth = false").unwrap().auth);
        assert!(toml::from_str::<Config>("auth = true").unwrap().auth);
    }

    #[test]
    fn apply_env_overrides_all_fields() {
        let _guard = env_guard();
        let keys = [
            "FORGE_BOT_BIND",
            "FORGE_BOT_ADMIN_TOKEN",
            "FORGE_BOT_MENTION",
            "FORGE_BOT_MAX_CONCURRENCY",
            "FORGE_BOT_WORKSPACE_ROOT",
            "FORGE_BOT_SESSION_DIR",
            "FORGEJO_WEBHOOK_SECRET",
            "FORGEJO_TOKEN",
            "FORGEJO_BASE_URL",
            "FORGEJO_BOT_USERNAME",
        ];
        let saved = save_env(&keys);
        unsafe {
            std::env::set_var("FORGE_BOT_BIND", "1.2.3.4:1234");
            std::env::set_var("FORGE_BOT_ADMIN_TOKEN", "env-admin-token");
            std::env::set_var("FORGE_BOT_MENTION", "@env");
            std::env::set_var("FORGE_BOT_MAX_CONCURRENCY", "7");
            std::env::set_var("FORGE_BOT_WORKSPACE_ROOT", "/tmp/env-ws");
            std::env::set_var("FORGE_BOT_SESSION_DIR", "/tmp/env-state");
            std::env::set_var("FORGEJO_WEBHOOK_SECRET", "env-secret");
            std::env::set_var("FORGEJO_TOKEN", "env-token");
            std::env::set_var("FORGEJO_BASE_URL", "http://env-forge");
            std::env::set_var("FORGEJO_BOT_USERNAME", "env-bot");
        }

        let mut config = Config::default();
        config.forges.forgejo = Some(ForgejoConfig::default());
        config.apply_env();

        assert_eq!(config.bind, "1.2.3.4:1234");
        assert_eq!(config.admin_token.as_deref(), Some("env-admin-token"));
        assert_eq!(config.mention, "@env");
        assert_eq!(config.session.workers, 7);
        assert_eq!(config.workspace.root, PathBuf::from("/tmp/env-ws"));
        assert_eq!(config.session.dir, PathBuf::from("/tmp/env-state"));
        let forgejo = config.forges.forgejo.unwrap();
        assert_eq!(forgejo.webhook_secret.as_deref(), Some("env-secret"));
        assert_eq!(forgejo.token.as_deref(), Some("env-token"));
        assert_eq!(forgejo.base_url, "http://env-forge");
        assert_eq!(forgejo.bot_username.as_deref(), Some("env-bot"));

        restore_env(&saved);
    }

    #[test]
    fn load_reads_or_falls_back_to_defaults() {
        let _guard = env_guard();
        // Keep ambient Forgejo env vars from leaking into the loaded config.
        let saved = save_env(&["FORGE_BOT_BIND", "FORGE_BOT_MENTION", "FORGEJO_TOKEN"]);
        unsafe {
            std::env::remove_var("FORGE_BOT_BIND");
            std::env::remove_var("FORGE_BOT_MENTION");
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "bind = \"127.0.0.1:9999\"\nmention = \"@bot\"\n").unwrap();
        let config = Config::load(Some(&path)).unwrap();
        assert_eq!(config.bind, "127.0.0.1:9999");
        assert_eq!(config.mention, "@bot");

        // A missing file is fine: the defaults plus env apply.
        let config = Config::load(Some(&dir.path().join("missing.toml"))).unwrap();
        assert_eq!(config.bind, "0.0.0.0:8080");

        // Structurally invalid TOML is a configuration error.
        std::fs::write(&path, "not = [valid").unwrap();
        let error = Config::load(Some(&path)).unwrap_err();
        assert!(error.to_string().contains("failed to parse"));

        restore_env(&saved);
    }
}
