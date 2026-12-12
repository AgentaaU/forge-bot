//! Provision additional reviewer accounts. Active identities are immutable
//! until restart, so always check the on-disk users as well.
use std::io::Write;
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
    email: String,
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

fn staging_error(error: std::io::Error) -> Error {
    let message = match error.kind() {
        std::io::ErrorKind::ReadOnlyFilesystem => {
            "Configuration directory is read-only. For the packaged systemd service, enable the provisioning drop-in and restart forge-bot"
        }
        std::io::ErrorKind::PermissionDenied => {
            "Cannot create a temporary file in the configuration directory. Check directory permissions"
        }
        _ => {
            "Cannot create a temporary file in the configuration directory. Check available space and filesystem access"
        }
    };
    (StatusCode::INTERNAL_SERVER_ERROR, message)
}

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
    } else if config.source_path.is_none() {
        Some("Start forge-bot with a writable TOML configuration file to create users.")
    } else if config.executor.passwd_file != Path::new("/etc/passwd") {
        Some("User creation requires the default /etc/passwd for executor.passwd_file.")
    } else if admin_token().is_none() {
        Some(
            "Set FORGE_BOT_FORGEJO_ADMIN_TOKEN to a separate Forgejo site administrator token with write:admin and restart forge-bot.",
        )
    } else {
        None
    }
}

pub(super) async fn create(
    State(state): State<AppState>,
    Json(request): Json<Request>,
) -> Result<StatusCode, Error> {
    if let Some(message) = setup_error(&state.config) {
        return Err((StatusCode::FORBIDDEN, message));
    }
    if access("/usr/sbin/useradd", Access::EXEC_OK).is_err()
        || access("/home", Access::WRITE_OK).is_err()
    {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "Linux account creation requires useradd and writable /home",
        ));
    }
    // Finish the transaction even if the operator closes the page.
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    tokio::spawn(async move {
        let _guard = LOCK
            .try_lock()
            .map_err(|_| (StatusCode::CONFLICT, "Another creation is in progress"))?;
        provision(
            &state.config,
            request,
            &admin_token().ok_or(DISABLED)?,
            Path::new("/home"),
            create_linux_user,
        )
        .await
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Check both accounts before retrying",
        )
    })??;
    Ok(StatusCode::NO_CONTENT)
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

async fn create_linux_user(name: String, home: PathBuf) -> bool {
    Command::new("/usr/sbin/useradd")
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .args(["--create-home", "--home-dir"])
        .arg(home)
        .args(["--user-group", "--key", "HOME_MODE=0700", "--", &name])
        .status()
        .await
        .is_ok_and(|s| s.success())
}

async fn provision(
    config: &Config,
    request: Request,
    admin: &str,
    homes: &Path,
    add_user: impl AsyncFnOnce(String, PathBuf) -> bool,
) -> Result<(), Error> {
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
    if user.validate_name_and_account(&login).is_err()
        || login.len() > 40
        || name != name.trim()
        || name.len() > 32
        || !name.starts_with(|c: char| c.is_ascii_lowercase())
        || name.bytes().any(|b| b.is_ascii_uppercase())
        || email.len() > 254
        || email.contains(char::is_whitespace)
        || !email
            .split_once('@')
            .is_some_and(|(l, r)| !l.is_empty() && !r.is_empty() && !r.contains('@'))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid login, email or Linux username",
        ));
    }

    let path = config
        .source_path
        .as_ref()
        .ok_or(DISABLED)?
        .canonicalize()
        .map_err(|_| CONFIG_READ)?;
    let raw = std::fs::read_to_string(&path).map_err(|_| CONFIG_READ)?;
    // Resolve the same bytes that will be extended and committed, including
    // FORGEJO_BASE_URL. Never store one instance's token for another.
    let mut disk: Config = toml::from_str(&raw).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot parse the active TOML configuration",
        )
    })?;
    disk.apply_env();
    let base = config
        .forges
        .forgejo
        .as_ref()
        .ok_or(DISABLED)?
        .base_url
        .trim_end_matches('/');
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
    for current in [config, &disk] {
        if current
            .users
            .iter()
            .any(|(id, u)| id.eq_ignore_ascii_case(&login) || u.host_user == *name)
            || current
                .effective_logins()
                .iter()
                .any(|id| id.eq_ignore_ascii_case(&login))
        {
            return Err(CONFLICT);
        }
    }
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
    let mut staged = tempfile::NamedTempFile::new_in(path.parent().ok_or(CONFIG_READ)?)
        .map_err(staging_error)?;
    // Validate the append before creating accounts (e.g. inline users tables).
    let prefix = format!("{raw}\n[users.{login}]\n");
    let table = toml::to_string(&user).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot serialize the new user configuration",
        )
    })?;
    toml::from_str::<Config>(&format!("{prefix}{table}")).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot append a user to the configuration. Use separate [users.<login>] tables",
        )
    })?;

    user.token = Some(create_forgejo_user(base, admin, &login, &email).await?);
    let partial = (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Forgejo user created. Check Linux account and config before retrying",
    );
    let table = toml::to_string(&user).map_err(|_| partial)?;
    write!(staged, "{prefix}{table}").map_err(|_| partial)?;
    staged.as_file().sync_all().map_err(|_| partial)?;
    // useradd can exit successfully when the directory already exists or
    // chmod fails. Recheck after the HTTP calls and verify the result.
    if !home_absent(&home)
        || !add_user(name.clone(), home.clone()).await
        || !private_home(config, name, &home)
    {
        return Err(partial);
    }
    if std::fs::read_to_string(&path).ok().as_ref() != Some(&raw) || staged.persist(path).is_err() {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Both accounts created but configuration was not saved. Reissue the user token and configure manually",
        ));
    }
    Ok(())
}

async fn create_forgejo_user(
    base: &str,
    admin: &str,
    login: &str,
    email: &str,
) -> Result<String, Error> {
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
    let response = client
        .post(format!("{base}/api/v1/admin/users"))
        .header("Authorization", format!("token {admin}"))
        .json(
            &json!({"username":login, "email":email, "password":password,
                      "must_change_password":false, "send_notify":false}),
        )
        .send()
        .await
        .map_err(|_| failed)?;
    if response.status() != StatusCode::CREATED {
        return Err(failed);
    }
    let partial = (
        StatusCode::BAD_GATEWAY,
        "Forgejo user created but token creation failed. Check the account before retrying",
    );
    let response = client.post(format!("{base}/api/v1/users/{login}/tokens"))
        .basic_auth(login, Some(password))
        .json(&json!({"name":"forge-bot", "scopes":["write:repository","write:issue","read:user","read:organization"]}))
        .send().await.map_err(|_| partial)?;
    if response.status() != StatusCode::CREATED {
        return Err(partial);
    }
    #[derive(serde::Deserialize)]
    struct Token {
        sha1: String,
    }
    response
        .json::<Token>()
        .await
        .ok()
        .map(|t| t.sha1)
        .filter(|t| !t.trim().is_empty())
        .ok_or(partial)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::HeaderMap, routing::post};
    use std::os::unix::fs::{PermissionsExt, chown, symlink};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn staging_errors_distinguish_read_only_mounts_from_permissions() {
        use std::io::ErrorKind;
        let readonly = staging_error(ErrorKind::ReadOnlyFilesystem.into());
        assert!(readonly.1.contains("read-only"));
        assert!(readonly.1.contains("systemd"));
        let denied = staging_error(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "private path",
        ));
        assert!(denied.1.contains("permissions"));
        assert!(!denied.1.contains("private path"));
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
        assert!(dir.join("config.toml").exists());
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
        for (raw, message) in [
            ("[invalid".to_string(), "Cannot parse"),
            (format!("users = {{}}\n{initial}"), "Cannot append"),
        ] {
            std::fs::write(&path, &raw).unwrap();
            let error = provision(&config, request(), "", &dir, never)
                .await
                .unwrap_err();
            assert!(error.1.contains(message), "{}", error.1);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }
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
    async fn provision_reviewer_and_preserve_config_only_on_success() {
        if let Ok(url) = std::env::var("FORGE_BOT_TEST_MOCK_URL") {
            return check_provisioning(&url).await;
        }
        let dir = tempfile::tempdir().unwrap();
        let raced_home = dir.path().join("forge_test_324");
        let first_token = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let app = Router::new()
            .route(
                "/api/v1/admin/users",
                post(
                    async |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                        assert_eq!(headers["authorization"], "token admin-secret");
                        assert_eq!(body["username"], "review-bot");
                        assert_eq!(body["email"], "review@example.org");
                        assert_eq!(body["must_change_password"], false);
                        assert!(body["password"].as_str().unwrap().len() >= 32);
                        StatusCode::CREATED
                    },
                ),
            )
            .route(
                "/api/v1/users/review-bot/tokens",
                post(
                    async move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                        assert!(
                            headers["authorization"]
                                .to_str()
                                .unwrap()
                                .starts_with("Basic ")
                        );
                        assert!(!body["scopes"].to_string().contains("admin"));
                        if first_token.swap(false, Ordering::Relaxed) {
                            std::fs::create_dir(&raced_home).unwrap();
                        }
                        (StatusCode::CREATED, Json(json!({"sha1":"user-secret"})))
                    },
                ),
            );
        run_mock_child(
            "webhook::provision::tests::provision_reviewer_and_preserve_config_only_on_success",
            app,
            dir.path(),
            true,
        )
        .await;
    }

    async fn check_provisioning(url: &str) {
        let dir = PathBuf::from(std::env::var_os("FORGE_BOT_TEST_MOCK_DIR").unwrap());
        let path = dir.join("config.toml");
        // Both Config::load and the drift check must use FORGEJO_BASE_URL.
        let original = "# keep this\n[forgejo]\nbase_url='https://other.example.org'\n[users.main]\nrole='default'\nhost_user='worker'";
        std::fs::write(&path, original).unwrap();
        let mut config = Config::load(Some(&path)).unwrap();
        assert_eq!(config.forges.forgejo.as_ref().unwrap().base_url, url);
        // Operator login is optional. The gateway uses its own Forgejo credential.
        assert!(!config.auth);
        assert!(config.admin_token.is_none());
        assert_eq!(setup_error(&config), None);
        let passwd = dir.join("passwd");
        config.executor.passwd_file = passwd.clone();
        let err = provision(&config, request(), "admin-secret", &dir, async |_, _| {
            panic!("home appeared during token request")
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
        provision(
            &config,
            request(),
            "admin-secret",
            &dir,
            async |name, home| {
                assert_eq!(name, "forge_test_324");
                assert_eq!(home, dir.join("forge_test_324"));
                make_home(&passwd, &name, &home, 0o700);
                true
            },
        )
        .await
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.starts_with(original));
        assert!(!raw.contains("admin-secret"));
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let saved = Config::load(Some(&path)).unwrap();
        assert_eq!(saved.forges.forgejo.as_ref().unwrap().base_url, url);
        let user = &saved.users["review-bot"];
        assert_eq!(user.role, UserRole::Reviewer);
        assert_eq!(user.host_user, "forge_test_324");
        assert_eq!(user.token.as_deref(), Some("user-secret"));
        assert!(user.agent_model.is_none());
        assert_eq!(
            provision(&config, request(), "", &dir, async |_, _| false).await,
            Err(CONFLICT)
        );
    }
}
