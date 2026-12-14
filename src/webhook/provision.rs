//! Create Forgejo and optional Linux accounts without changing the configuration. Active identities are immutable
//! until restart, so always check the on-disk users as well.
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::{Json, extract::State, http::StatusCode};
use rustix::fs::{Access, access};
use serde_json::json;
use tokio::process::Command;

use super::AppState;
use crate::config::{Config, UserConfig, UserRole};
use crate::executor::Executor;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    login: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    host_user: String,
}

type Error = (StatusCode, &'static str);
const DISABLED: Error = (StatusCode::FORBIDDEN, "Agent creation is disabled");
const CONFIG_READ: Error = (
    StatusCode::INTERNAL_SERVER_ERROR,
    "Cannot read the active configuration file",
);
const CONFLICT: Error = (
    StatusCode::CONFLICT,
    "Login, Linux user or home already exists",
);

fn admin_token() -> Option<String> {
    std::env::var("FORGE_BOT_FORGEJO_ADMIN_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

// Shown in Admin even when operator authentication is off. Never include
// credential values or deployment-specific paths in these messages.
pub(super) fn setup_error(config: &Config) -> Option<&'static str> {
    if config.forges.forgejo.is_none() {
        Some("Configure [forgejo] and restart forge-bot before creating users.")
    } else if admin_token().is_none() {
        Some(
            "Set FORGE_BOT_FORGEJO_ADMIN_TOKEN to a separate Forgejo site administrator token with write:admin and restart forge-bot.",
        )
    } else {
        None
    }
}

const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";
const USERADD: &str = "/usr/sbin/useradd";

fn check_linux_setup(config: &Config, systemd: bool) -> Result<(), Error> {
    if config.executor.passwd_file != Path::new("/etc/passwd") {
        return Err((
            StatusCode::FORBIDDEN,
            "Linux account creation requires the default /etc/passwd for executor.passwd_file.",
        ));
    }
    if systemd && access(SYSTEMD_RUN, Access::EXEC_OK).is_err() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "The packaged service requires systemd-run for Linux account creation",
        ));
    }
    if access(USERADD, Access::EXEC_OK).is_err() || access("/home", Access::WRITE_OK).is_err() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "Linux account creation requires useradd and writable /home",
        ));
    }
    Ok(())
}

pub(super) async fn create(
    State(state): State<AppState>,
    Json(request): Json<Request>,
) -> Result<axum::response::Response, Error> {
    if let Some(message) = setup_error(&state.config) {
        return Err((StatusCode::FORBIDDEN, message));
    }
    let systemd = std::env::var("FORGE_BOT_SYSTEMD_USERADD").as_deref() == Ok("1");
    if !request.host_user.is_empty() {
        check_linux_setup(&state.config, systemd)?;
    }
    // Finish the transaction even if the operator closes the page.
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let snippet = tokio::spawn(async move {
        let _guard = LOCK
            .try_lock()
            .map_err(|_| (StatusCode::CONFLICT, "Another creation is in progress"))?;
        provision(
            &state.config,
            request,
            &admin_token().ok_or(DISABLED)?,
            Path::new("/home"),
            async |name, home| {
                useradd_command(systemd, name, home)
                    .status()
                    .await
                    .is_ok_and(|s| s.success())
            },
        )
        .await
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Check the requested accounts before retrying",
        )
    })??;
    Ok(super::fresh((
        StatusCode::CREATED,
        Json(json!({"config": snippet})),
    )))
}

fn home_absent(home: &Path) -> bool {
    matches!(std::fs::symlink_metadata(home), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn private_home(config: &Config, name: &str, home: &Path) -> bool {
    // Read the new passwd entry with the same parser used at startup.
    let Ok(executor) = Executor::from_config(&config.executor) else {
        return false;
    };
    let Some(account) = executor.account(name) else {
        return false;
    };
    account.uid != 0
        && account.home == home
        && std::fs::symlink_metadata(home).is_ok_and(|meta| {
            meta.is_dir() && meta.uid() == account.uid && meta.mode() & 0o7777 == 0o700
        })
}

fn useradd_command(systemd: bool, name: String, home: PathBuf) -> Command {
    // The packaged gateway cannot write the account databases. Only delegate
    // the fixed useradd command, and wait for its exit before checking passwd.
    let mut command = if systemd {
        let mut run = Command::new(SYSTEMD_RUN);
        run.args([
            "--system",
            "--no-ask-password",
            "--wait",
            "--collect",
            "--property=ProtectSystem=true",
            "--property=NoNewPrivileges=true",
            "--property=UMask=0077",
            "--",
            USERADD,
        ]);
        run
    } else {
        Command::new(USERADD)
    };
    command
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .args(["--create-home", "--home-dir"])
        .arg(home)
        .args(["--user-group", "--key", "HOME_MODE=0700", "--", &name]);
    command
}

async fn check_linux_account(name: &str, homes: &Path) -> Result<PathBuf, Error> {
    let home = homes.join(name);
    if !home_absent(&home) {
        return Err(CONFLICT);
    }
    for database in ["passwd", "group"] {
        let result = Command::new("/usr/bin/getent")
            .env_clear()
            .args([database, name])
            .stdout(std::process::Stdio::null())
            .status()
            .await;
        match result.ok().and_then(|s| s.code()) {
            Some(2) => (),
            Some(0) => return Err(CONFLICT),
            _ => {
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Could not check Linux accounts",
                ));
            }
        }
    }
    Ok(home)
}

async fn provision(
    config: &Config,
    request: Request,
    admin: &str,
    homes: &Path,
    add_user: impl AsyncFnOnce(String, PathBuf) -> bool,
) -> Result<String, Error> {
    let Request {
        login,
        email,
        host_user,
    } = request;
    let mut user = UserConfig {
        role: UserRole::Reviewer,
        host_user,
        agent: None,
        agent_model: None,
        token: None,
    };
    let name = &user.host_user;
    // A Forgejo-only request returns a template. The operator must supply
    // an existing host_user before the reviewer can run.
    let valid_identity = if name.is_empty() {
        crate::config::is_valid_user_identifier(&login)
    } else {
        user.validate_name_and_account(&login).is_ok()
            && name == name.trim()
            && name.len() <= 32
            && name.starts_with(|c: char| c.is_ascii_lowercase())
            && !name.bytes().any(|b| b.is_ascii_uppercase())
    };
    if !valid_identity
        || login.len() > 40
        || email.len() > 254
        || email.contains(char::is_whitespace)
        || (!email.is_empty()
            && !email
                .split_once('@')
                .is_some_and(|(l, r)| !l.is_empty() && !r.is_empty() && !r.contains('@')))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid login, email or Linux username",
        ));
    }

    let base = config
        .forges
        .forgejo
        .as_ref()
        .ok_or(DISABLED)?
        .base_url
        .trim_end_matches('/');
    // Include pending operator edits when a configuration file is present.
    let disk = if let Some(path) = &config.source_path {
        let raw = std::fs::read_to_string(path).map_err(|_| CONFIG_READ)?;
        let mut disk: Config = toml::from_str(&raw).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cannot parse the active TOML configuration",
            )
        })?;
        disk.apply_env();
        if disk
            .forges
            .forgejo
            .as_ref()
            .is_none_or(|f| f.base_url.trim_end_matches('/') != base)
        {
            return Err((
                StatusCode::CONFLICT,
                "Forgejo configuration changed. Restart forge-bot before creating users",
            ));
        }
        Some(disk)
    } else {
        None
    };
    for current in std::iter::once(config).chain(disk.as_ref()) {
        if current.users.iter().any(|(id, u)| {
            id.eq_ignore_ascii_case(&login) || (!name.is_empty() && u.host_user == *name)
        }) || current
            .effective_logins()
            .iter()
            .any(|id| id.eq_ignore_ascii_case(&login))
        {
            return Err(CONFLICT);
        }
    }
    let home = if name.is_empty() {
        None
    } else {
        Some(check_linux_account(name, homes).await?)
    };
    let (client, password) = create_forgejo_user(base, admin, &login, &email).await?;
    // useradd can exit successfully when the directory already exists or
    // chmod fails. Recheck after the HTTP calls and verify the result.
    if let Some(home) = home
        && (!home_absent(&home)
            || !add_user(name.clone(), home.clone()).await
            || !private_home(config, name, &home))
    {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Forgejo user created. Check the Linux account before retrying",
        ));
    }
    // Only issue a token once all requested accounts are ready. Authenticate as the
    // new user, keeping the site administrator credential out of this request.
    #[derive(serde::Deserialize)]
    struct Token {
        sha1: String,
    }
    let failed = (
        StatusCode::BAD_GATEWAY,
        "Requested accounts created. Could not confirm token creation. Check Forgejo and issue a replacement token manually.",
    );
    let response = client
        .post(format!("{base}/api/v1/users/{login}/tokens"))
        .basic_auth(&login, Some(password))
        .json(&json!({
            "name": "forge-bot",
            "scopes": ["write:repository", "write:issue", "read:user", "read:organization"]
        }))
        .send()
        .await
        .map_err(|_| failed)?;
    if response.status() != StatusCode::CREATED {
        return Err(failed);
    }
    let token = response.json::<Token>().await.map_err(|_| failed)?;
    if token.sha1.trim().is_empty() {
        return Err(failed);
    }
    user.token = Some(token.sha1);
    let fields = toml::to_string(&user).map_err(|_| failed)?;
    Ok(format!("[users.{login}]\n{fields}"))
}

async fn create_forgejo_user(
    base: &str,
    admin: &str,
    login: &str,
    email: &str,
) -> Result<(reqwest::Client, String), Error> {
    let failed = (
        StatusCode::BAD_GATEWAY,
        "Could not confirm Forgejo user creation. Check login, email and admin permissions",
    );
    let url = url::Url::parse(base).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Invalid Forgejo base URL",
        )
    })?;
    if url.scheme() != "https"
        && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Use an HTTPS Forgejo URL or a local loopback address",
        ));
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| failed)?;
    let password = format!("Aa1!{}", uuid::Uuid::new_v4());
    // Forgejo requires an email even when the operator leaves it blank.
    let email = if email.is_empty() {
        format!("{login}@example.invalid")
    } else {
        email.to_owned()
    };
    let body = json!({
        "username": login,
        "email": email,
        "password": password,
        "must_change_password": false,
        "send_notify": false,
    });
    let response = client
        .post(format!("{base}/api/v1/admin/users"))
        .header("Authorization", format!("token {admin}"))
        .json(&body)
        .send()
        .await
        .map_err(|_| failed)?;
    if response.status() != StatusCode::CREATED {
        return Err(failed);
    }
    Ok((client, password))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::HeaderMap, routing::post};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::os::unix::fs::{PermissionsExt, chown, symlink};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn packaged_service_delegates_only_useradd_and_waits_for_it() {
        let unit = include_str!("../../contrib/forge-bot.system.service");
        assert!(unit.lines().any(|l| l == "ProtectSystem=full"));
        assert!(!unit.contains("ReadWritePaths="));
        assert!(
            unit.lines()
                .any(|l| l == "Environment=FORGE_BOT_SYSTEMD_USERADD=1")
        );

        let command =
            |systemd| useradd_command(systemd, "reviewer".into(), "/home/reviewer".into());
        let direct = command(false);
        let delegated = command(true);
        assert_eq!(direct.as_std().get_program(), USERADD);
        assert_eq!(delegated.as_std().get_program(), SYSTEMD_RUN);
        let args: Vec<_> = delegated.as_std().get_args().collect();
        assert!(args.iter().any(|arg| *arg == "--wait"));
        let separator = args.iter().position(|arg| *arg == "--").unwrap();
        assert_eq!(args[separator + 1], USERADD);
        assert!(
            args[separator + 2..]
                .iter()
                .copied()
                .eq(direct.as_std().get_args())
        );
    }

    fn request() -> Request {
        Request {
            login: "review-bot".into(),
            host_user: "forge_test_324".into(),
            email: "review@example.org".into(),
        }
    }

    #[tokio::test]
    async fn invalid_and_existing_accounts_are_rejected_before_creation() {
        let mut req = request();
        req.host_user = "../root".into();
        let never = async |_, _| panic!("unexpected account creation");
        assert_eq!(
            provision(&Config::default(), req, "", Path::new("/home"), never)
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );

        let mut req = request();
        req.email = "invalid".into();
        assert_eq!(
            provision(&Config::default(), req, "", Path::new("/home"), never)
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[forgejo]\n[users.REVIEW-bot]\nrole='human'").unwrap();
        let config = Config::load(Some(&path)).unwrap();
        assert_eq!(
            provision(&config, request(), "", dir.path(), never).await,
            Err(CONFLICT)
        );
    }

    // Run only the configuration consumer in a child. The parent serves the
    // mock while other tests can keep using their own environment.
    async fn run_mock_child(test: &str, app: Router, dir: &Path, override_url: bool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", test, "--nocapture"])
            .env("FORGE_BOT_TEST_MOCK_DIR", dir)
            .env("FORGE_BOT_TEST_MOCK_URL", &url)
            .env_remove("FORGE_BOT_ADMIN_TOKEN")
            .env_remove("FORGE_BOT_FORGEJO_ADMIN_TOKEN")
            .env_remove("FORGEJO_BASE_URL")
            .env_remove("FORGEJO_BOT_USERNAME")
            .env_remove("FORGEJO_TOKEN");
        if override_url {
            child
                .env("FORGEJO_BASE_URL", &url)
                .env("FORGE_BOT_FORGEJO_ADMIN_TOKEN", "admin-secret");
        }
        let output = child.output().await.unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // An obsolete --exact filter also exits successfully with zero tests.
        assert!(dir.join("config.toml").exists() || dir.join("settings/config.toml").exists());
    }

    #[tokio::test]
    async fn reject_config_drift_and_untrimmed_api_input_before_side_effects() {
        if let Ok(url) = std::env::var("FORGE_BOT_TEST_MOCK_URL") {
            return check_rejected_requests(&url).await;
        }
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().fallback(async move || {
            counter.fetch_add(1, Ordering::Relaxed);
            StatusCode::BAD_REQUEST
        });
        let dir = tempfile::tempdir().unwrap();
        run_mock_child(
            "webhook::provision::tests::reject_config_drift_and_untrimmed_api_input_before_side_effects",
            app,
            dir.path(),
            false,
        ).await;
        assert_eq!(hits.load(Ordering::Relaxed), 0);
    }

    async fn check_rejected_requests(url: &str) {
        let dir = PathBuf::from(std::env::var_os("FORGE_BOT_TEST_MOCK_DIR").unwrap());
        let path = dir.join("config.toml");
        let initial = format!("[forgejo]\nbase_url='{url}'");
        std::fs::write(&path, &initial).unwrap();
        let config = Config::load(Some(&path)).unwrap();
        assert_eq!(config.forges.forgejo.as_ref().unwrap().base_url, url);
        assert!(
            setup_error(&config)
                .unwrap()
                .contains("FORGE_BOT_FORGEJO_ADMIN_TOKEN")
        );
        let never = async |_, _| panic!("unexpected account creation");
        for raw in [
            "[forgejo]\nbase_url='https://other.example.org'",
            "[users.main]\nrole='default'",
        ] {
            std::fs::write(&path, raw).unwrap();
            let err = provision(&config, request(), "", &dir, never)
                .await
                .unwrap_err();
            assert_eq!(err.0, StatusCode::CONFLICT);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }
        std::fs::write(&path, "[invalid").unwrap();
        let error = provision(&config, request(), "", &dir, never)
            .await
            .unwrap_err();
        assert!(error.1.contains("Cannot parse"));
        std::fs::write(&path, &initial).unwrap();
        let req = serde_json::from_value(json!({
            "login":"review-bot", "email":"review@example.org", "host_user":"forge_test_324 "
        }))
        .unwrap();
        assert_eq!(
            provision(&config, req, "", &dir, never)
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), initial);
    }

    fn make_home(passwd: &Path, name: &str, home: &Path, mode: u32) {
        std::fs::create_dir(home).unwrap();
        if home.metadata().unwrap().uid() == 0 {
            chown(home, Some(1000), None).unwrap();
        }
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(mode)).unwrap();
        let uid = home.metadata().unwrap().uid();
        std::fs::write(
            passwd,
            format!("{name}:x:{uid}:1000::{}:/bin/sh\n", home.display()),
        )
        .unwrap();
    }

    #[test]
    fn home_must_match_non_root_passwd_entry_without_following_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let passwd = dir.path().join("passwd");
        config.executor.passwd_file = passwd.clone();
        let home = dir.path().join("worker");
        make_home(&passwd, "worker", &home, 0o700);
        assert!(private_home(&config, "worker", &home));
        assert!(!private_home(&config, "other", &home));
        let uid = home.metadata().unwrap().uid();
        for (id, path) in [(0, &home), (uid + 1, &home), (uid, &passwd)] {
            std::fs::write(
                &passwd,
                format!("worker:x:{id}:1000::{}:/bin/sh\n", path.display()),
            )
            .unwrap();
            assert!(!private_home(&config, "worker", &home));
        }
        std::fs::write(
            &passwd,
            format!("worker:x:{uid}:1000::{}:/bin/sh\n", home.display()),
        )
        .unwrap();
        let target = dir.path().join("target");
        std::fs::rename(&home, &target).unwrap();
        symlink(target, &home).unwrap();
        assert!(!private_home(&config, "worker", &home));
    }

    #[tokio::test]
    async fn provision_with_read_only_config_and_reviewer_token() {
        if let Ok(url) = std::env::var("FORGE_BOT_TEST_MOCK_URL") {
            return check_provisioning(&url).await;
        }
        let dir = tempfile::tempdir().unwrap();
        let auth = Arc::new(std::sync::Mutex::new(String::new()));
        let expected = auth.clone();
        let token_requests = Arc::new(AtomicUsize::new(0));
        let tokens = token_requests.clone();
        let raced_home = dir.path().join("forge_test_324");
        let unexpected = Arc::new(AtomicUsize::new(0));
        let hits = unexpected.clone();
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let app = Router::new()
            .route(
                "/api/v1/admin/users",
                post(
                    async move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                        assert_eq!(headers["authorization"], "token admin-secret");
                        let login = body["username"].as_str().unwrap();
                        let Some(email) = body["email"].as_str().filter(|s| !s.is_empty()) else {
                            return StatusCode::UNPROCESSABLE_ENTITY;
                        };
                        match login {
                            "review-bot" => assert_eq!(email, "review@example.org"),
                            "blank-bot" | "omitted-bot" => {
                                assert_eq!(email, format!("{login}@example.invalid"))
                            }
                            _ => panic!("unexpected login {login}"),
                        }
                        assert_eq!(body["must_change_password"], false);
                        assert!(body["password"].as_str().unwrap().len() >= 32);
                        let password = body["password"].as_str().unwrap();
                        *auth.lock().unwrap() =
                            format!("Basic {}", STANDARD.encode(format!("{login}:{password}")));
                        if first.swap(false, Ordering::Relaxed) {
                            std::fs::create_dir(&raced_home).unwrap();
                        }
                        StatusCode::CREATED
                    },
                ),
            )
            .route(
                "/api/v1/users/{login}/tokens",
                post(
                    async move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                        assert_eq!(headers["authorization"], expected.lock().unwrap().as_str());
                        assert_eq!(
                            body["scopes"],
                            json!([
                                "write:repository",
                                "write:issue",
                                "read:user",
                                "read:organization"
                            ])
                        );
                        if tokens.fetch_add(1, Ordering::Relaxed) == 0 {
                            return (
                                StatusCode::FORBIDDEN,
                                Json(json!({"message": "private upstream detail"})),
                            );
                        }
                        (StatusCode::CREATED, Json(json!({"sha1":"reviewer-secret"})))
                    },
                ),
            )
            .fallback(async move || {
                hits.fetch_add(1, Ordering::Relaxed);
                StatusCode::BAD_REQUEST
            });
        run_mock_child(
            "webhook::provision::tests::provision_with_read_only_config_and_reviewer_token",
            app,
            dir.path(),
            true,
        )
        .await;
        assert_eq!(token_requests.load(Ordering::Relaxed), 6);
        assert_eq!(unexpected.load(Ordering::Relaxed), 0);
    }

    async fn check_provisioning(url: &str) {
        let dir = PathBuf::from(std::env::var_os("FORGE_BOT_TEST_MOCK_DIR").unwrap());
        let config_dir = dir.join("settings");
        std::fs::create_dir(&config_dir).unwrap();
        let path = config_dir.join("config.toml");
        // An inline users table also rules out relying on appendable TOML.
        let original = "# keep this\nusers = {}\n[forgejo]\nbase_url='https://other.example.org'";
        std::fs::write(&path, original).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let inode = path.metadata().unwrap().ino();
        let mut config = Config::load(Some(&path)).unwrap();
        assert_eq!(config.forges.forgejo.as_ref().unwrap().base_url, url);
        // Operator login is optional. The gateway uses its own Forgejo credential.
        assert!(!config.auth);
        assert!(config.admin_token.is_none());
        let passwd = dir.join("passwd");
        config.executor.passwd_file = passwd.clone();
        assert_eq!(setup_error(&config), None);
        assert_eq!(
            check_linux_setup(&config, false).unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        let err = provision(&config, request(), "admin-secret", &dir, async |_, _| {
            panic!("home appeared during Forgejo request")
        })
        .await
        .unwrap_err();
        assert!(err.1.contains("Forgejo user created"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_dir(dir.join("forge_test_324")).unwrap();
        let err = provision(&config, request(), "admin-secret", &dir, async |_, _| false)
            .await
            .unwrap_err();
        assert!(err.1.contains("Forgejo user created"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let err = provision(
            &config,
            request(),
            "admin-secret",
            &dir,
            async |name, home| {
                make_home(&passwd, &name, &home, 0o755);
                true
            },
        )
        .await
        .unwrap_err();
        assert!(err.1.contains("Forgejo user created"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_dir(dir.join("forge_test_324")).unwrap();
        std::fs::remove_file(&passwd).unwrap();
        let err = provision(
            &config,
            request(),
            "admin-secret",
            &dir,
            async |name, home| {
                make_home(&passwd, &name, &home, 0o700);
                true
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_GATEWAY);
        assert!(err.1.contains("Requested accounts created"));
        assert!(!err.1.contains("private upstream detail"));
        assert!(dir.join("forge_test_324").is_dir());
        std::fs::remove_dir(dir.join("forge_test_324")).unwrap();
        std::fs::remove_file(&passwd).unwrap();
        // Another user without a host account must not conflict.
        config
            .users
            .insert("alice".into(), toml::from_str("role='human'").unwrap());
        for input in [
            json!({"login":"blank-bot", "host_user":""}),
            json!({"login":"omitted-bot"}),
            json!({"login":"blank-bot", "email":"", "host_user":"forge_test_325"}),
            json!({"login":"omitted-bot", "host_user":"forge_test_326"}),
            json!({"login":"review-bot", "email":"review@example.org", "host_user":"forge_test_324"}),
        ] {
            let req: Request = serde_json::from_value(input).unwrap();
            let login = req.login.clone();
            let host_user = req.host_user.clone();
            let snippet = provision(&config, req, "admin-secret", &dir, async |name, home| {
                assert!(!host_user.is_empty(), "unexpected Linux account creation");
                assert_eq!(name, host_user);
                assert_eq!(home, dir.join(&host_user));
                make_home(&passwd, &name, &home, 0o700);
                true
            })
            .await
            .unwrap();
            let parsed: Config = toml::from_str(&snippet).unwrap();
            let reviewer = &parsed.users[&login];
            assert_eq!(reviewer.role, UserRole::Reviewer);
            assert_eq!(reviewer.host_user, host_user);
            assert_eq!(reviewer.token.as_deref(), Some("reviewer-secret"));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(path.metadata().unwrap().ino(), inode);
        assert_eq!(std::fs::read_dir(&config_dir).unwrap().count(), 1);
        std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            provision(&config, request(), "", &dir, async |_, _| false).await,
            Err(CONFLICT)
        );
    }
}
