//! Command line entry point.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use forge_bot::agent::AgentRegistry;
use forge_bot::config::Config;

#[derive(Debug, Parser)]
#[command(
    name = "forge-bot",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("FORGE_BOT_COMMIT"), ")"),
    about = "Route forge @agent mentions to coding agents"
)]
struct Cli {
    /// Path to the TOML configuration file.
    #[arg(short, long, env = "FORGE_BOT_CONFIG", global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the webhook server (default).
    Serve,
    /// Run only the polling ingester.
    Poll,
    /// Validate the configuration and print a summary.
    Check,
    #[command(hide = true)]
    PiRegistered { source: String },
    /// Estimate host load without loading service configuration.
    Load {
        /// Print the decision and readings as JSON.
        #[arg(long)]
        json: bool,
    },
}

fn main() -> anyhow::Result<ExitCode> {
    let cli = Cli::parse();
    let config = || {
        forge_bot::init_tracing();
        Config::load(cli.config.as_deref())
    };
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => tokio::runtime::Runtime::new()?.block_on(forge_bot::serve(config()?))?,
        Command::Poll => tokio::runtime::Runtime::new()?.block_on(forge_bot::poll(config()?))?,
        Command::PiRegistered { source } => {
            return Ok(forge_bot::webhook::pi_registered::status(&source));
        }
        Command::Check => print_summary(&config()?)?,
        Command::Load { json } => {
            let report = forge_bot::load::sample().evaluate();
            if !report.warnings.is_empty() {
                eprintln!(
                    "Missing or invalid readings: {}",
                    report.warnings.join(", ")
                );
            }
            if json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
        }
    }

    Ok(ExitCode::SUCCESS)
}

fn print_summary(config: &Config) -> anyhow::Result<()> {
    println!("bind:          {}", config.bind);
    println!("mention:       {}", config.mention);
    let agents = AgentRegistry::from_config(config);
    println!("default agent: {}", agents.default_name());
    println!("agents:        {}", agents.names().join(", "));
    println!(
        "automatic fallback: {}",
        if config.capacity.fallback {
            "enabled"
        } else {
            "disabled"
        }
    );

    let forges = forge_bot::build_adapters(config);
    let mut names: Vec<_> = forges.keys().cloned().collect();
    names.sort();
    println!("forges:        {}", names.join(", "));
    if config.pet.url.trim().is_empty() {
        println!("pet:           disabled");
    } else {
        println!(
            "pet:           {}",
            forge_bot::pet::alert_endpoint(&config.pet.url)?
        );
    }

    if names.is_empty() {
        eprintln!("warning: no forges are configured; the server will reject every webhook");
    }
    if config.policy.allowed_users.is_empty()
        && config.policy.allowed_repos.is_empty()
        && !config.policy.allow_all
    {
        eprintln!(
            "warning: only configured agents can mention peers. Set allowed_users or allowed_repos to allow human requests"
        );
    }
    if let Some(forgejo) = &config.forges.forgejo
        && forgejo.webhook_secret.is_none()
    {
        eprintln!("warning: forgejo webhook secret is not set; webhooks will be rejected");
    }

    // Resolve the explicit users and validate their Linux accounts, so a typo
    // is reported by `check` instead of at the first mention.
    let identities = forge_bot::identity::Identities::resolve(config, &agents.names())?;
    let executor = forge_bot::executor::Executor::from_config(&config.executor)?;
    executor.validate_users(&identities)?;
    // The cgroup executor forks natively and needs a writable cgroup v2
    // hierarchy; fail fast when it is missing instead of letting every
    // mention fail at spawn time.
    executor.ensure_cgroup_root()?;
    let global_token = config
        .forges
        .forgejo
        .as_ref()
        .and_then(|forgejo| forgejo.token.as_deref());
    for user in identities.users() {
        if user.is_agent()
            && user.role != forge_bot::config::UserRole::Default
            && user.effective_token(global_token).is_none()
        {
            eprintln!(
                "warning: user `{}` has no token; it cannot reply or use the API",
                user.id
            );
        }
    }
    let users: Vec<String> = identities
        .users()
        .iter()
        .map(|user| format!("{}={}", user.id, user.host_user))
        .collect();
    println!("users:         {}", users.join(", "));
    Ok(())
}
