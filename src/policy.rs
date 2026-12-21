//! Authorization policy.
//!
//! A webhook is authenticated by its signature, but authentication is not
//! authorization: we still need to decide whether *this user* may trigger the
//! bot on *this repository*.

use std::collections::HashSet;

use crate::config::PolicyConfig;
use crate::error::{BotError, Result};
use crate::forge::ForgeMessage;

/// Authorizes incoming triggers.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    allow_all: bool,
    allowed_users: HashSet<String>,
    allowed_repos: HashSet<String>,
    ignored_users: HashSet<String>,
}

impl Policy {
    pub fn new(config: &PolicyConfig) -> Self {
        Self {
            allow_all: config.allow_all,
            allowed_users: config
                .allowed_users
                .iter()
                .map(|u| u.to_lowercase())
                .collect(),
            allowed_repos: config
                .allowed_repos
                .iter()
                .map(|r| r.to_lowercase())
                .collect(),
            ignored_users: config
                .ignored_users
                .iter()
                .map(|u| u.to_lowercase())
                .collect(),
        }
    }

    /// Scope for human requests and automatic CI recovery. A user-only
    /// policy covers every repository, while two empty lists cover none.
    pub(crate) fn repo_in_scope(&self, repo: &str) -> bool {
        if self.allowed_repos.is_empty() {
            !self.allowed_users.is_empty()
        } else {
            self.allowed_repos.contains(&repo.to_lowercase())
        }
    }

    /// Agent mentions alone do not enable issue reconciliation or merges.
    pub(crate) fn workflow_enabled(&self, repo: &str) -> bool {
        self.allow_all || self.repo_in_scope(repo)
    }

    /// A configured creator can receive a peer mention wherever Forgejo
    /// permits it. CI also checks repository scope before lookup and enqueue.
    pub(crate) fn authorize_pr(&self, repo: &str, author: &str, agent: bool) -> Result<()> {
        if !agent && !self.repo_in_scope(repo) {
            return Err(BotError::Unauthorized(
                "repository is not allowed for automatic work".into(),
            ));
        }
        if !author.is_empty()
            && !self.is_ignored(author)
            && (agent || self.allowed_users.contains(&author.to_lowercase()))
        {
            Ok(())
        } else {
            Err(BotError::Unauthorized(
                "PR author is not trusted for automatic work".into(),
            ))
        }
    }

    /// Add a user to the ignore list (e.g. the bot's own login).
    pub fn ignore_user(&mut self, user: impl Into<String>) {
        self.ignored_users.insert(user.into().to_lowercase());
    }

    /// Should the author be skipped (bot self-replies, known loops, ...)?
    pub fn is_ignored(&self, author: &str) -> bool {
        self.ignored_users.contains(&author.to_lowercase())
    }

    /// Authorize a message, returning a descriptive error when denied.
    pub fn authorize(&self, message: &ForgeMessage) -> Result<()> {
        self.authorize_with_agent(message, false)
    }

    /// Forgejo controls where configured agents can post handoffs.
    pub(crate) fn authorize_with_agent(&self, message: &ForgeMessage, agent: bool) -> Result<()> {
        if self.is_ignored(&message.author) {
            return Err(BotError::Unauthorized(format!(
                "author `{}` is ignored",
                message.author
            )));
        }

        if agent || self.allow_all {
            return Ok(());
        }

        let user_ok = self.allowed_users.is_empty()
            || self.allowed_users.contains(&message.author.to_lowercase());

        if user_ok && self.repo_in_scope(&message.repository) {
            Ok(())
        } else {
            Err(BotError::Unauthorized(format!(
                "`{}` is not allowed to trigger the bot on `{}`",
                message.author, message.repository
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::location::ForgeKind;
    use url::Url;

    fn msg(author: &str, repo: &str) -> ForgeMessage {
        ForgeMessage {
            forge: ForgeKind::Forgejo,
            location: Url::parse("https://forge.example.com/o/r/issues/1").unwrap(),
            body: "@agent hi".into(),
            author: author.into(),
            repository: repo.into(),
            comment_id: None,
            review_id: None,
            number: Some(1),
            is_pull_request: false,
            linked_issue: None,
            event: "issue_comment".into(),
            title: None,
            reply_target: Default::default(),
        }
    }

    #[test]
    fn peer_notifications_bypass_repository_scope_but_ci_stays_restricted() {
        for allow_all in [false, true] {
            let mut config = PolicyConfig {
                allow_all,
                ..Default::default()
            };
            let policy = Policy::new(&config);
            assert!(policy.authorize_pr("o/r", "bot", true).is_ok());
            assert!(policy.authorize_pr("o/r", "stranger", false).is_err());
            config.allowed_repos = vec!["O/R".into()];
            let policy = Policy::new(&config);
            assert!(policy.authorize_pr("o/r", "bot", true).is_ok());
            assert!(policy.authorize_pr("o/r", "stranger", false).is_err());

            config.allowed_users = vec!["Trusted".into()];
            let policy = Policy::new(&config);
            assert!(policy.authorize_pr("o/r", "trusted", false).is_ok());
            assert!(policy.authorize_pr("o/r", "bot", true).is_ok());
            assert!(policy.authorize_pr("o/other", "trusted", false).is_err());
            assert!(policy.authorize_pr("o/other", "bot", true).is_ok());
            assert!(!policy.repo_in_scope("o/other"));
            assert!(policy.authorize_pr("o/r", "stranger", false).is_err());
            assert!(policy.authorize_pr("o/r", "", false).is_err());

            config.allowed_repos.clear();
            let mut policy = Policy::new(&config);
            assert!(policy.authorize_pr("o/other", "trusted", false).is_ok());
            policy.ignore_user("TRUSTED");
            policy.ignore_user("BOT");
            assert!(policy.authorize_pr("o/r", "trusted", false).is_err());
            assert!(policy.authorize_pr("o/r", "bot", true).is_err());
        }
    }

    #[test]
    fn only_configured_agents_can_mention_peers_by_default() {
        let mut policy = Policy::new(&PolicyConfig::default());
        assert!(policy.authorize(&msg("alice", "o/r")).is_err());
        assert!(
            policy
                .authorize_with_agent(&msg("bot", "o/r"), true)
                .is_ok()
        );
        policy.ignore_user("bot");
        assert!(
            policy
                .authorize_with_agent(&msg("bot", "o/r"), true)
                .is_err()
        );
    }

    #[test]
    fn allow_all_allows_everyone() {
        let policy = Policy::new(&PolicyConfig {
            allow_all: true,
            ..Default::default()
        });
        assert!(policy.authorize(&msg("stranger", "any/repo")).is_ok());
    }

    #[test]
    fn user_allow_list_is_case_insensitive() {
        let policy = Policy::new(&PolicyConfig {
            allowed_users: vec!["Alice".into()],
            ..Default::default()
        });
        assert!(policy.authorize(&msg("alice", "o/r")).is_ok());
        assert!(policy.authorize(&msg("bob", "o/r")).is_err());
    }

    #[test]
    fn repo_allow_list() {
        let policy = Policy::new(&PolicyConfig {
            allowed_repos: vec!["Org/Repo".into()],
            ..Default::default()
        });
        assert!(policy.authorize(&msg("anyone", "org/repo")).is_ok());
        assert!(policy.authorize(&msg("anyone", "org/other")).is_err());
    }

    #[test]
    fn agent_handoffs_bypass_allowlists_but_honor_explicit_ignores() {
        let mut policy = Policy::new(&PolicyConfig {
            allowed_users: vec!["alice".into()],
            allowed_repos: vec!["o/r".into()],
            ..Default::default()
        });
        assert!(
            policy
                .authorize_with_agent(&msg("bot", "o/r"), true)
                .is_ok()
        );
        assert!(policy.authorize(&msg("bot", "o/r")).is_err());
        assert!(
            policy
                .authorize_with_agent(&msg("bot", "o/other"), true)
                .is_ok()
        );
        policy.ignore_user("bot");
        assert!(
            policy
                .authorize_with_agent(&msg("bot", "o/r"), true)
                .is_err()
        );
    }

    #[test]
    fn ignored_user_wins() {
        let mut policy = Policy::new(&PolicyConfig {
            allow_all: true,
            ..Default::default()
        });
        policy.ignore_user("botty");
        assert!(policy.authorize(&msg("botty", "o/r")).is_err());
    }
}
