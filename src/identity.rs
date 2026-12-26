//! Explicit multi-user identity resolution.
//!
//! Every run belongs to a configured `[users.<id>]` account; there is no
//! implicit single-account mode. [`Identities::resolve`] turns the configured
//! users into validated [`UserRuntime`]s that carry the effective login, Linux
//! account, optional adapter, model and token.
//!
//! Resolution is deliberately separate from construction: [`Identities::resolve`]
//! only reads configuration and the registered agent names, so it can run
//! before any network or filesystem work and reject invalid configurations
//! before the first webhook is acknowledged.

use std::collections::HashSet;
use std::sync::Arc;

use crate::config::{Config, UserRole, is_valid_user_identifier};
use crate::error::{BotError, Result};

/// The resolved runtime of one agent user.
#[derive(Debug, Clone)]
pub struct UserRuntime {
    /// Stable table key, used to scope state and to address the user.
    pub id: String,
    /// Effective Forgejo login this user is addressed by.
    pub login: String,
    /// Real Linux account the agent runs as.
    pub host_user: String,
    /// Role of the user.
    pub role: UserRole,
    /// Optional adapter override.
    pub agent: Option<String>,
    /// Optional model ID configured for this user.
    pub agent_model: Option<String>,
    /// Forge token for this user. `None` means no own token; the default user
    /// may fall back to the global token at request time.
    pub token: Option<String>,
}

impl UserRuntime {
    /// The mention that addresses this user.
    pub fn trigger(&self) -> String {
        format!("@{}", self.login)
    }

    /// Whether this user runs an agent. A human is a notification recipient
    /// only and is never routed a run.
    pub fn is_agent(&self) -> bool {
        self.role.is_agent()
    }

    /// Whether this user is a human recipient.
    pub fn is_human(&self) -> bool {
        self.role == UserRole::Human
    }

    /// Token to use for this user. A user's own token always wins; only the
    /// default user falls back to the global token, so a non-default user
    /// never acts as the default bot.
    pub fn effective_token<'a>(&'a self, global: Option<&'a str>) -> Option<&'a str> {
        self.token
            .as_deref()
            .or_else(|| (self.role == UserRole::Default).then_some(global).flatten())
    }

    /// Whether `body` addresses this login as a complete handle.
    ///
    /// The trailing boundary prevents `@bot` from capturing `@bot-reviewer`,
    /// and the leading boundary keeps email-like `user@bot` text from matching.
    pub fn is_mentioned(&self, body: &str) -> bool {
        crate::mention::find_user_mention(body, &self.login).is_some()
    }
}

/// Work left after a Navigator round.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum NavigationScope {
    Orchestrator,
    Planner,
    Default,
    None,
}

/// Final step choices after applying role preferences and fallbacks.
#[derive(Debug, Clone, Default)]
pub struct NavigatorTargets {
    pub orchestrator: String,
    pub planner: String,
    pub default: String,
}

impl NavigatorTargets {
    // Several choices can name the same account. Check the actual role
    // before any role that would fall back to it.
    pub(crate) fn scope_for(&self, choice: &str) -> Option<NavigationScope> {
        Some(match choice {
            "none" => NavigationScope::None,
            login if login == self.default => NavigationScope::Default,
            login if login == self.planner => NavigationScope::Planner,
            login if login == self.orchestrator => NavigationScope::Orchestrator,
            _ => return None,
        })
    }
}

/// Complete set of logins required by an orchestrator delegation prompt.
#[derive(Debug, Clone)]
pub struct OrchestratorTargets {
    pub default: String,
    pub planner: String,
    pub orchestrator: String,
}

/// The resolved identity set for a running bot.
#[derive(Debug, Clone)]
pub struct Identities {
    users: Vec<Arc<UserRuntime>>,
}

impl Identities {
    /// Every configured user in configuration order.
    pub fn users(&self) -> &[Arc<UserRuntime>] {
        &self.users
    }

    /// Look up a user by id.
    pub fn get(&self, user_id: &str) -> Option<&Arc<UserRuntime>> {
        self.users.iter().find(|user| user.id == user_id)
    }

    /// The one user with `role = "default"`.
    pub fn default_user(&self) -> &Arc<UserRuntime> {
        self.users
            .iter()
            .find(|user| user.role == UserRole::Default)
            .expect("resolution guarantees exactly one default user")
    }

    pub(crate) fn navigator_targets(&self) -> NavigatorTargets {
        let choice = |scope| {
            let target = self.navigator_target(scope).expect("implementation role");
            // "none" is also a valid login. A colon cannot occur in a login.
            match target.login.as_str() {
                "none" => "user:none".to_owned(),
                login => login.to_owned(),
            }
        };
        NavigatorTargets {
            orchestrator: choice(NavigationScope::Orchestrator),
            planner: choice(NavigationScope::Planner),
            default: choice(NavigationScope::Default),
        }
    }

    pub(crate) fn navigator_target(&self, scope: NavigationScope) -> Option<&UserRuntime> {
        let roles: &[UserRole] = match scope {
            NavigationScope::Orchestrator => &[UserRole::Orchestrator, UserRole::Planner],
            NavigationScope::Planner => &[UserRole::Planner],
            NavigationScope::Default => &[],
            NavigationScope::None => return None,
        };
        Some(
            roles
                .iter()
                .find_map(|role| self.users.iter().find(|user| user.role == *role))
                .unwrap_or_else(|| self.default_user()),
        )
    }

    fn peers(&self, role: UserRole, login: &str) -> impl Iterator<Item = &Arc<UserRuntime>> {
        self.users
            .iter()
            .filter(move |user| user.role == role && !user.login.eq_ignore_ascii_case(login))
    }

    /// Select one reviewer in stable configuration order, excluding the submitter.
    pub fn reviewer_for(&self, login: &str) -> Option<&Arc<UserRuntime>> {
        self.peers(UserRole::Reviewer, login).next()
    }

    pub(crate) fn orchestrator_targets(
        &self,
        owner: &UserRuntime,
        forgejo_issue: bool,
    ) -> std::result::Result<OrchestratorTargets, &'static str> {
        // Forgejo checks the assignment with the recipient's own API client.
        // Only the default account can inherit the global token.
        let peer = |role| {
            self.peers(role, &owner.login)
                .find(|user| !forgejo_issue || user.token.is_some())
                .map(|user| user.login.clone())
        };
        // Only a separate child issue can start a new conversation
        // with the same account. A PR handoff stays on the same PR.
        let orchestrator = peer(UserRole::Orchestrator)
            .or_else(|| (forgejo_issue && owner.token.is_some()).then(|| owner.login.clone()));
        let (planner, orchestrator) = match (peer(UserRole::Planner), orchestrator) {
            (Some(planner), Some(orchestrator)) => (planner, orchestrator),
            (None, None) => {
                return Err(
                    "Cannot build the orchestrator prompt. Configure eligible accounts for planner_login and orchestrator_login.",
                );
            }
            (None, _) => {
                return Err(
                    "Cannot build the orchestrator prompt. Configure an eligible planner for planner_login.",
                );
            }
            (_, None) => {
                return Err(
                    "Cannot build the orchestrator prompt. Configure an eligible orchestrator for orchestrator_login.",
                );
            }
        };
        Ok(OrchestratorTargets {
            default: self.default_user().login.clone(),
            planner,
            orchestrator,
        })
    }

    /// Every configured human recipient, in configuration order.
    pub fn humans(&self) -> Vec<&Arc<UserRuntime>> {
        self.users.iter().filter(|user| user.is_human()).collect()
    }

    /// Select one human recipient in configuration order.
    ///
    /// An agent is told to mention this login when it needs a person to do
    /// something it cannot (a privilege request, an account registration, ...).
    pub fn human_for(&self) -> Option<&Arc<UserRuntime>> {
        self.users.iter().find(|user| user.is_human())
    }

    /// Every configured human a comment body addresses, in configuration order.
    ///
    /// Used to deliver a notification when an agent mentions a person; humans
    /// are never routed as agent runs.
    pub fn human_mentions(&self, body: &str) -> Vec<&Arc<UserRuntime>> {
        self.users
            .iter()
            .filter(|user| user.is_human() && user.is_mentioned(body))
            .collect()
    }

    pub fn by_login(&self, login: &str) -> Option<&Arc<UserRuntime>> {
        self.users
            .iter()
            .find(|user| user.login.eq_ignore_ascii_case(login))
    }

    /// Resolve the single user a comment body addresses.
    ///
    /// Rejects an empty mention (no configured user) and any comment that
    /// addresses more than one distinct user.
    pub fn recipient(&self, body: &str) -> Result<&Arc<UserRuntime>> {
        match self.matching_users(body).as_slice() {
            [] => Err(BotError::Unauthorized(
                "no configured agent user was mentioned".into(),
            )),
            [only] => Ok(only),
            many => {
                let logins: Vec<&str> = many.iter().map(|user| user.login.as_str()).collect();
                Err(BotError::Unauthorized(format!(
                    "comment addresses multiple agent users: {}",
                    logins.join(", ")
                )))
            }
        }
    }

    /// Every configured *agent* user a comment body addresses, in
    /// configuration order. Humans are excluded: addressing a human must not
    /// start an agent run.
    pub fn matching_users(&self, body: &str) -> Vec<&Arc<UserRuntime>> {
        self.matching_user_mentions(body)
            .into_iter()
            .map(|(user, _)| user)
            .collect()
    }

    /// Resolve users and their original mention offsets together.
    pub fn matching_user_mentions(
        &self,
        body: &str,
    ) -> Vec<(&Arc<UserRuntime>, std::ops::Range<usize>)> {
        // Ordinary reports may quote commands or include addresses anywhere.
        // Require a leading agent while retaining the multiple-recipient check.
        let start = body.len() - body.trim_start().len();
        if !body[start..].starts_with('@') {
            return vec![];
        }
        let matches = self.agent_mentions(body);
        if matches.iter().any(|(_, range)| range.start == start) {
            matches
        } else {
            vec![]
        }
    }

    /// Include non-leading handles when checking historical handoffs.
    /// Live requests must go through `matching_user_mentions`.
    pub(crate) fn agent_mentions(
        &self,
        body: &str,
    ) -> Vec<(&Arc<UserRuntime>, std::ops::Range<usize>)> {
        self.users
            .iter()
            .filter(|user| user.is_agent())
            .filter_map(|user| {
                crate::mention::find_user_mention(body, &user.login).map(|range| (user, range))
            })
            .collect()
    }

    /// Resolve identities from configuration.
    ///
    /// `agent_names` is the set of registered adapter names, used to reject a
    /// user that selects an unknown adapter. At least one `[users.*]` table is
    /// required; the legacy single-account mode was removed.
    pub fn resolve(config: &Config, agent_names: &[String]) -> Result<Self> {
        if config.users.is_empty() {
            return Err(BotError::Config(
                "at least one [users.*] table is required; forge-bot no longer runs a \
                 single implicit account"
                    .into(),
            ));
        }
        if config.forges.forgejo.is_none() {
            return Err(BotError::Config(
                "explicit [users.*] configuration requires a [forgejo] section".into(),
            ));
        }

        let mut users = Vec::with_capacity(config.users.len());
        let mut defaults = 0usize;
        let mut seen_logins: HashSet<String> = HashSet::new();

        for (id, user) in &config.users {
            user.validate_name_and_account(id)?;
            if user.role == UserRole::Default {
                defaults += 1;
            }

            let login = config.effective_login(id, user.role);
            if !is_valid_user_identifier(&login) {
                return Err(BotError::Config(format!(
                    "user `{id}` derives an invalid login `{login}`"
                )));
            }
            if !seen_logins.insert(login.to_ascii_lowercase()) {
                return Err(BotError::Config(format!(
                    "user `{id}` derives a duplicate login `{login}`"
                )));
            }

            if let Some(agent) = &user.agent
                && !agent_names.iter().any(|name| name == agent)
            {
                return Err(BotError::Config(format!(
                    "user `{id}` selects unregistered agent `{agent}`"
                )));
            }

            users.push(Arc::new(UserRuntime {
                id: id.clone(),
                login,
                host_user: user.host_user.trim().to_owned(),
                role: user.role,
                agent: user.agent.clone(),
                agent_model: user.agent_model.clone(),
                token: user.token.clone(),
            }));
        }

        match defaults {
            1 => {}
            0 => {
                return Err(BotError::Config(
                    "explicit [users.*] configuration needs exactly one role = \"default\"".into(),
                ));
            }
            n => {
                return Err(BotError::Config(format!(
                    "explicit [users.*] configuration has {n} default users; exactly one is required"
                )));
            }
        }

        Ok(Self { users })
    }
}

/// Whether `body` contains `@<login>` as a complete handle.
#[cfg(test)]
fn mention_login(body: &str, login: &str) -> bool {
    crate::mention::find_user_mention(body, login).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ForgejoConfig, UserConfig};

    fn config_with_users(users: &[(&str, UserRole, &str)]) -> Config {
        let mut config = Config::default();
        config.forges.forgejo = Some(ForgejoConfig {
            bot_username: Some("shylock-bot".into()),
            ..Default::default()
        });
        for (id, role, host) in users {
            config.users.insert(
                (*id).to_owned(),
                UserConfig {
                    role: *role,
                    host_user: (*host).to_owned(),
                    agent: None,
                    agent_model: None,
                    token: None,
                },
            );
        }
        config
    }

    fn names() -> Vec<String> {
        vec!["codex".into(), "pi-rpc".into()]
    }

    #[test]
    fn navigator_prefers_role_then_user_id_and_falls_back_to_default_login() {
        use NavigationScope::*;
        let mut config = config_with_users(&[
            ("worker", UserRole::Default, "agent"),
            ("plan", UserRole::Planner, "agent"),
            ("lead-z", UserRole::Orchestrator, "agent"),
            ("lead-a", UserRole::Orchestrator, "agent"),
        ]);
        for (lead, plan) in [
            ("lead-a", "plan"),
            ("plan", "plan"),
            ("shylock-bot", "shylock-bot"),
        ] {
            let ids = Identities::resolve(&config, &names()).unwrap();
            assert_eq!(ids.navigator_target(Orchestrator).unwrap().login, lead);
            assert_eq!(ids.navigator_target(Planner).unwrap().login, plan);
            assert_eq!(ids.navigator_target(Default).unwrap().login, "shylock-bot");
            assert!(ids.navigator_target(None).is_none());
            config.users.remove("lead-a");
            config.users.remove("lead-z");
            if lead == "plan" {
                config.users.remove("plan");
            }
        }
    }

    #[test]
    fn navigator_distinguishes_the_none_login_from_no_handoff() {
        let config = config_with_users(&[
            ("worker", UserRole::Default, "agent"),
            ("none", UserRole::Planner, "agent"),
            ("other", UserRole::Planner, "agent"),
        ]);
        let ids = Identities::resolve(&config, &names()).unwrap();
        let targets = ids.navigator_targets();
        assert_eq!(targets.orchestrator, "user:none");
        assert_eq!(targets.planner, "user:none");
        assert!(matches!(
            targets.scope_for("none"),
            Some(NavigationScope::None)
        ));
        let scope = targets.scope_for("user:none").unwrap();
        assert!(matches!(scope, NavigationScope::Planner));
        assert_eq!(ids.navigator_target(scope).unwrap().login, "none");
        assert!(targets.scope_for("other").is_none());
    }

    #[test]
    fn selects_one_reviewer_and_never_the_submitter() {
        let config = config_with_users(&[
            ("bot", UserRole::Default, "agent"),
            ("review-a", UserRole::Reviewer, "reviewer"),
            ("review-b", UserRole::Reviewer, "reviewer"),
        ]);
        let identities = Identities::resolve(&config, &names()).unwrap();
        assert_eq!(identities.reviewer_for("bot").unwrap().login, "review-a");
        assert_eq!(
            identities.reviewer_for("REVIEW-A").unwrap().login,
            "review-b"
        );
        let config = config_with_users(&[("bot", UserRole::Default, "agent")]);
        assert!(
            Identities::resolve(&config, &names())
                .unwrap()
                .reviewer_for("bot")
                .is_none()
        );
    }

    #[test]
    fn humans_are_recipients_not_routed_agents() {
        let config = config_with_users(&[
            ("bot", UserRole::Default, "agent"),
            ("reviewer", UserRole::Reviewer, "reviewer"),
            ("alice", UserRole::Human, ""),
        ]);
        let identities = Identities::resolve(&config, &names()).unwrap();
        assert_eq!(identities.humans().len(), 1);
        assert_eq!(identities.human_for().unwrap().login, "alice");
        assert!(identities.get("alice").unwrap().is_human());

        // A human mention never routes an agent run...
        assert!(identities.recipient("@alice please").is_err());
        assert!(identities.matching_users("@alice please").is_empty());
        // ... but it is discoverable for notification delivery.
        assert_eq!(identities.human_mentions("@alice please").len(), 1);
        // The human can still address an agent.
        assert_eq!(
            identities.recipient("@shylock-bot do it").unwrap().id,
            "bot"
        );
    }

    #[test]
    fn quoted_mentions_do_not_make_a_comment_ambiguous() {
        let config = config_with_users(&[
            ("shylock-bot", UserRole::Default, "agent"),
            ("shylock-reviewer", UserRole::Reviewer, "reviewer"),
        ]);
        let identities = Identities::resolve(&config, &names()).unwrap();
        let body = "@shylock-reviewer review the head `b8affa0`; the dry run renders \
                    `@shylock-bot` with no `--agent`";
        assert_eq!(identities.matching_users(body).len(), 1);
        assert_eq!(
            identities.recipient(body).unwrap().login,
            "shylock-reviewer"
        );
        // A genuine two-user mention is still ambiguous.
        assert!(
            identities
                .recipient("@shylock-bot and @shylock-reviewer")
                .is_err()
        );
    }

    #[test]
    fn empty_users_is_rejected() {
        let config = Config::default();
        let error = Identities::resolve(&config, &names()).unwrap_err();
        assert!(error.to_string().contains("[users.*]"));
    }

    #[test]
    fn resolves_users_with_derived_logins() {
        let config = config_with_users(&[
            ("shylock-bot", UserRole::Default, "agent"),
            ("shylock-reviewer", UserRole::Reviewer, "reviewer"),
        ]);
        let identities = Identities::resolve(&config, &names()).unwrap();
        assert_eq!(identities.users().len(), 2);
        // The default inherits the configured bot username...
        assert_eq!(identities.default_user().login, "shylock-bot");
        // ... while a reviewer uses its table key.
        assert_eq!(
            identities.get("shylock-reviewer").unwrap().login,
            "shylock-reviewer"
        );
    }

    #[test]
    fn effective_token_prefers_own_and_only_the_default_inherits_global() {
        let mut config = config_with_users(&[
            ("shylock-bot", UserRole::Default, "agent"),
            ("shylock-reviewer", UserRole::Reviewer, "reviewer"),
        ]);
        config.users.get_mut("shylock-reviewer").unwrap().token = Some("reviewer-token".into());
        let identities = Identities::resolve(&config, &names()).unwrap();
        assert_eq!(
            identities
                .get("shylock-bot")
                .unwrap()
                .effective_token(Some("global")),
            Some("global")
        );
        assert_eq!(
            identities
                .get("shylock-reviewer")
                .unwrap()
                .effective_token(Some("global")),
            Some("reviewer-token")
        );

        // Without its own token a reviewer never inherits the global one.
        config.users.get_mut("shylock-reviewer").unwrap().token = None;
        let identities = Identities::resolve(&config, &names()).unwrap();
        assert_eq!(
            identities
                .get("shylock-reviewer")
                .unwrap()
                .effective_token(Some("global")),
            None
        );
        assert_eq!(
            identities
                .get("shylock-bot")
                .unwrap()
                .effective_token(Some("global")),
            Some("global")
        );
    }

    #[test]
    fn default_login_falls_back_to_table_key() {
        let mut config = config_with_users(&[("primary", UserRole::Default, "agent")]);
        config.forges.forgejo.as_mut().unwrap().bot_username = None;
        let identities = Identities::resolve(&config, &names()).unwrap();
        assert_eq!(identities.default_user().login, "primary");
    }

    #[test]
    fn requires_exactly_one_default() {
        let none = config_with_users(&[("a", UserRole::Reviewer, "agent")]);
        assert!(Identities::resolve(&none, &names()).is_err());

        let two = config_with_users(&[
            ("a", UserRole::Default, "agent"),
            ("b", UserRole::Default, "agent2"),
        ]);
        assert!(Identities::resolve(&two, &names()).is_err());
    }

    #[test]
    fn rejects_duplicate_logins_case_insensitively() {
        // The default derives `shylock-bot`; the reviewer id collides with it.
        let config = config_with_users(&[
            ("shylock-bot", UserRole::Default, "agent"),
            ("SHYLOCK-BOT", UserRole::Reviewer, "reviewer"),
        ]);
        let error = Identities::resolve(&config, &names()).unwrap_err();
        assert!(error.to_string().contains("duplicate login"));
    }

    #[test]
    fn rejects_invalid_ids_accounts_and_agents() {
        let bad_id = config_with_users(&[("bad id", UserRole::Default, "agent")]);
        assert!(Identities::resolve(&bad_id, &names()).is_err());

        let bad_account = config_with_users(&[("a", UserRole::Default, "root")]);
        assert!(Identities::resolve(&bad_account, &names()).is_err());

        let mut unknown_agent = config_with_users(&[("a", UserRole::Default, "agent")]);
        unknown_agent.users.get_mut("a").unwrap().agent = Some("nope".into());
        assert!(Identities::resolve(&unknown_agent, &names()).is_err());
    }

    #[test]
    fn requires_forgejo() {
        let mut config = config_with_users(&[("a", UserRole::Default, "agent")]);
        config.forges.forgejo = None;
        assert!(Identities::resolve(&config, &names()).is_err());
    }

    #[test]
    fn recipient_requires_exactly_one_user() {
        let config = config_with_users(&[
            ("shylock-bot", UserRole::Default, "agent"),
            ("shylock-reviewer", UserRole::Reviewer, "reviewer"),
        ]);
        let identities = Identities::resolve(&config, &names()).unwrap();

        let user = identities.recipient("@shylock-reviewer do it").unwrap();
        assert_eq!(user.id, "shylock-reviewer");

        assert!(identities.recipient("no mention here").is_err());
        assert!(
            identities
                .recipient("@shylock-bot and @shylock-reviewer")
                .is_err()
        );
    }

    #[test]
    fn login_boundary_does_not_capture_a_longer_handle() {
        let config = config_with_users(&[
            ("bot", UserRole::Default, "agent"),
            ("bot-reviewer", UserRole::Reviewer, "reviewer"),
        ]);
        let identities = Identities::resolve(&config, &names()).unwrap();
        let user = identities.recipient("@bot-reviewer review").unwrap();
        assert_eq!(user.id, "bot-reviewer");
    }

    #[test]
    fn mention_login_rules() {
        assert!(mention_login("@bot hello", "bot"));
        assert!(mention_login("hey @bot", "bot"));
        assert!(mention_login("hey @Bot!", "bot"));
        assert!(!mention_login("@bot-reviewer", "bot"));
        assert!(!mention_login("mail me at user@bot.com", "bot"));
        assert!(!mention_login("@bot", ""));
        assert!(!mention_login("nothing", "bot"));
        assert!(mention_login("@böt?", "böt"));
    }

    #[test]
    fn accepts_user_model_without_adapter_mapping() {
        let mut config = config_with_users(&[("a", UserRole::Default, "agent")]);
        config.users.get_mut("a").unwrap().agent = Some("codex".into());
        config.users.get_mut("a").unwrap().agent_model = Some("gpt-fast".into());
        let identities = Identities::resolve(&config, &names()).unwrap();
        assert_eq!(
            identities.users()[0].agent_model.as_deref(),
            Some("gpt-fast")
        );
    }

    #[test]
    fn parses_explicit_user_table() {
        let raw = r#"
[forgejo]
bot_username = "shylock-bot"

[users.shylock-bot]
role = "default"
host_user = "agent"

[users.shylock-reviewer]
role = "reviewer"
host_user = "shylock-reviewer"
agent = "codex"
agent_model = "gpt-fast"
"#;
        let config: Config = toml::from_str(raw).unwrap();
        assert_eq!(config.users.len(), 2);
        assert_eq!(
            config
                .users
                .get("shylock-reviewer")
                .unwrap()
                .agent
                .as_deref(),
            Some("codex")
        );
        assert_eq!(
            config.effective_login("shylock-bot", UserRole::Default),
            "shylock-bot"
        );
        let identities = Identities::resolve(&config, &names()).unwrap();
        assert_eq!(identities.users().len(), 2);
    }

    #[test]
    fn role_is_required() {
        let raw = "[users.a]\nhost_user = \"agent\"\n";
        assert!(toml::from_str::<Config>(raw).is_err());
    }
}
