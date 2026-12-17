//! End-to-end checkout tests against a local dumb HTTP Git remote.

use super::*;
use axum::{Router, http::StatusCode, routing::get};

async fn git(dir: &Path, args: &[&str]) -> String {
    run_git(&Executor::direct(), None, dir, args)
        .await
        .unwrap()
        .trim()
        .to_owned()
}

async fn remote(root: &Path) -> ForgeMessage {
    git(root, &["init", "-b", "trunk"]).await;
    commit(root, "base").await;
    git(root, &["update-server-info"]).await;
    let files = root.join(".git");
    let router = Router::new().route(
        "/Org/My-Repo.git/{*path}",
        get(
            move |axum::extract::Path(path): axum::extract::Path<String>| async move {
                if !Path::new(&path)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
                {
                    return Err(StatusCode::BAD_REQUEST);
                }
                fs::read(files.join(path)).map_err(|_| StatusCode::NOT_FOUND)
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut message = msg();
    message.location = format!("http://{addr}/Org/My-Repo/issues/3")
        .parse()
        .unwrap();
    message
}

async fn commit(dir: &Path, text: &str) {
    fs::write(dir.join("file"), text).unwrap();
    git(dir, &["add", "file"]).await;
    git(
        dir,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            text,
        ],
    )
    .await;
}

async fn common(dir: &Path) -> PathBuf {
    git(dir, &["rev-parse", "--git-common-dir"]).await.into()
}

async fn age(dir: &Path) {
    let admin = git(dir, &["rev-parse", "--absolute-git-dir"]).await;
    for path in [dir, Path::new(&admin)] {
        File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(600))
            .unwrap();
    }
}

#[tokio::test]
async fn concurrent_issues_share_history_and_resume_dirty_work_on_linked_pr() {
    let temp = tempfile::tempdir().unwrap();
    let first = remote(temp.path()).await;
    let mut second = first.clone();
    second.number = Some(4);
    let config = WorkspaceConfig {
        root: temp.path().join("workspaces"),
        ..Default::default()
    };
    let manager = workspace_manager(&config);
    let other = workspace_manager(&config);
    let (a, b) = tokio::join!(
        manager.prepare(&first, &[], None, None),
        other.prepare(&second, &[], None, None),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a, b);
    assert_eq!(common(&a).await, common(&b).await);
    assert_eq!(
        git(&a, &["rev-parse", "HEAD"]).await,
        git(&b, &["rev-parse", "HEAD"]).await
    );
    tokio::join!(commit(&a, "first"), commit(&b, "second"));
    assert_eq!(git(&a, &["log", "-1", "--format=%s"]).await, "first");
    assert_eq!(git(&b, &["log", "-1", "--format=%s"]).await, "second");

    git(&a, &["switch", "-c", "topic"]).await;
    fs::write(a.join("file"), "dirty").unwrap();
    commit(temp.path(), "upstream").await;
    git(temp.path(), &["update-server-info"]).await;
    let mut pr = first.clone();
    pr.number = Some(5);
    pr.is_pull_request = true;
    pr.linked_issue = Some(crate::forge::IssueRef {
        repository: None,
        number: 3,
    });
    assert_eq!(manager.prepare(&pr, &[], None, None).await.unwrap(), a);
    assert_eq!(git(&a, &["branch", "--show-current"]).await, "topic");
    assert_eq!(fs::read_to_string(a.join("file")).unwrap(), "dirty");
    pr.linked_issue.as_mut().unwrap().repository = Some("other/project".into());
    let separate = manager.prepare(&pr, &[], None, None).await.unwrap();
    assert_ne!(separate, a);
    assert_eq!(
        fs::read_to_string(separate.join("file")).unwrap(),
        "upstream"
    );
}

#[tokio::test]
async fn cleanup_unregisters_only_the_expired_managed_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let mut message = remote(temp.path()).await;
    message.forge = ForgeKind::GitLab;
    let root = temp.path().join("workspaces");
    let manager = workspace_manager(&WorkspaceConfig {
        root,
        ..Default::default()
    });
    let user = Some("worker");
    let expired = manager.prepare(&message, &[], None, user).await.unwrap();
    message.number = Some(4);
    let active = manager.prepare(&message, &[], None, user).await.unwrap();
    message.number = Some(5);
    let manual = manager.path_for(&message, user);
    git(
        &active,
        &["worktree", "add", "--detach", manual.to_str().unwrap()],
    )
    .await;
    message.number = Some(6);
    let locked = manager.prepare(&message, &[], None, user).await.unwrap();
    git(&active, &["worktree", "lock", locked.to_str().unwrap()]).await;
    // A copied gitfile must never retire the protected checkout's registration.
    message.number = Some(7);
    let copy = manager.path_for(&message, user);
    fs::create_dir(&copy).unwrap();
    fs::copy(active.join(".git"), copy.join(".git")).unwrap();
    for path in [&expired, &active, &manual, &locked, &copy] {
        age(path).await;
    }
    let protected = HashSet::from([active.clone()]);
    let retention = Duration::from_secs(60);
    let repo = common(&active).await;
    let lock = worktree::lock(&repo).await.unwrap();
    assert!(
        manager
            .retire_stale(retention, &protected)
            .unwrap()
            .is_none()
    );
    drop(lock);
    manager
        .retire_stale(retention, &protected)
        .unwrap()
        .unwrap()
        .purge()
        .unwrap();
    assert!(!expired.exists());
    let list = git(&active, &["worktree", "list", "--porcelain"]).await;
    assert!(!list.contains(expired.to_str().unwrap()));
    assert!(list.contains(manual.to_str().unwrap()));
    assert_eq!(common(&manual).await, repo);
    assert_eq!(common(&locked).await, repo);
    assert!(copy.join(".git").is_file());
    commit(&active, "still active").await;
    message.number = Some(3);
    assert_eq!(
        manager.prepare(&message, &[], None, user).await.unwrap(),
        expired
    );
}

#[tokio::test]
async fn agent_users_on_one_host_have_separate_backing_repositories() {
    let temp = tempfile::tempdir().unwrap();
    let message = remote(temp.path()).await;
    let home = temp.path().join("home");
    let account = crate::executor::HostAccount {
        name: "agent".into(),
        uid: 1000,
        gid: 1000,
        home: home.clone(),
    };
    let executor = Executor::with_accounts_for_tests([(account.name.clone(), account)].into());
    let mut manager = WorkspaceManager::new(&WorkspaceConfig::default(), Arc::new(executor));
    manager.shared_hosts.insert("agent".into());
    let a = manager
        .prepare(&message, &[], Some("agent"), Some("alice"))
        .await
        .unwrap();
    let b = manager
        .prepare(&message, &[], Some("agent"), Some("bob"))
        .await
        .unwrap();
    assert_eq!(a.parent(), Some(home.as_path()));
    assert_eq!(b.parent(), Some(home.as_path()));
    assert_ne!(common(&a).await, common(&b).await);
}

async fn fixture(root: &Path) -> (WorkspaceManager, ForgeMessage) {
    let manager = workspace_manager(&WorkspaceConfig {
        root: root.join("workspaces"),
        ..Default::default()
    });
    (manager, remote(root).await)
}

#[tokio::test]
async fn nested_locked_worktree_protects_only_its_parent() {
    let temp = tempfile::tempdir().unwrap();
    let (manager, mut message) = fixture(temp.path()).await;
    let parent = manager.prepare(&message, &[], None, None).await.unwrap();
    message.number = Some(4);
    let sibling = manager.prepare(&message, &[], None, None).await.unwrap();
    let nested = parent.join(".worktrees/experiment");
    git(
        &parent,
        &[
            "worktree",
            "add",
            "--detach",
            "--lock",
            ".worktrees/experiment",
        ],
    )
    .await;
    fs::write(nested.join("file"), "keep").unwrap();
    age(&parent).await;
    age(&sibling).await;
    manager
        .retire_stale(Duration::from_secs(60), &HashSet::new())
        .unwrap()
        .unwrap()
        .purge()
        .unwrap();
    assert!(!sibling.exists());
    assert_eq!(fs::read_to_string(nested.join("file")).unwrap(), "keep");
    assert_eq!(common(&nested).await, common(&parent).await);
}

#[tokio::test]
async fn copied_gitfile_is_rejected_before_modifying_the_repository() {
    let temp = tempfile::tempdir().unwrap();
    let (manager, mut message) = fixture(temp.path()).await;
    let original = manager.prepare(&message, &[], None, None).await.unwrap();
    git(&original, &["config", "user.name", "unchanged"]).await;
    let config = common(&original).await.join("config");
    let before = fs::read(&config).unwrap();
    message.number = Some(4);
    let copy = manager.path_for(&message, None);
    fs::create_dir(&copy).unwrap();
    fs::copy(original.join(".git"), copy.join(".git")).unwrap();
    assert!(manager.prepare(&message, &[], None, None).await.is_err());
    assert_eq!(fs::read(config).unwrap(), before);
    assert_eq!(
        fs::read(copy.join(".git")).unwrap(),
        fs::read(original.join(".git")).unwrap()
    );
}

#[tokio::test]
async fn new_checkout_tracks_changed_default_without_moving_existing_head() {
    let temp = tempfile::tempdir().unwrap();
    let (manager, mut message) = fixture(temp.path()).await;
    let old = manager.prepare(&message, &[], None, None).await.unwrap();
    git(temp.path(), &["switch", "-c", "main"]).await;
    commit(temp.path(), "new default").await;
    git(temp.path(), &["update-server-info"]).await;
    message.number = Some(4);
    let new = manager.prepare(&message, &[], None, None).await.unwrap();
    assert_eq!(fs::read_to_string(new.join("file")).unwrap(), "new default");
    assert_eq!(git(&old, &["log", "-1", "--format=%s"]).await, "base");
}

#[tokio::test]
async fn locked_tracking_ref_and_stale_origin_head_do_not_block_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let remote = temp.path();
    let (manager, mut message) = fixture(remote).await;
    let old = manager.prepare(&message, &[], None, None).await.unwrap();
    assert_eq!(
        git(&old, &["rev-parse", "origin/trunk"]).await,
        git(&old, &["rev-parse", "HEAD"]).await
    );
    git(
        &old,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ],
    )
    .await;
    let lock = common(&old).await.join("refs/remotes/origin/topic.lock");
    File::create_new(&lock).unwrap();

    git(remote, &["switch", "-c", "main"]).await;
    commit(remote, "new default").await;
    git(remote, &["branch", "topic"]).await;
    git(remote, &["update-server-info"]).await;
    message.number = Some(4);
    let new = manager.prepare(&message, &[], None, None).await.unwrap();
    assert!(lock.exists());
    assert_eq!(git(&new, &["branch", "--show-current"]).await, "");
    assert_eq!(
        git(&new, &["rev-parse", "HEAD"]).await,
        git(remote, &["rev-parse", "HEAD"]).await
    );
}

#[tokio::test]
async fn broken_remote_head_cannot_reuse_previous_checkout_ref() {
    let temp = tempfile::tempdir().unwrap();
    let (manager, mut message) = fixture(temp.path()).await;
    let old = manager.prepare(&message, &[], None, None).await.unwrap();
    assert_eq!(
        git(&old, &["rev-parse", "refs/forge-bot/checkout"]).await,
        git(&old, &["rev-parse", "HEAD"]).await
    );
    git(temp.path(), &["symbolic-ref", "HEAD", "refs/heads/missing"]).await;
    message.number = Some(4);
    let error = manager
        .prepare(&message, &[], None, None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("does not advertise HEAD"),
        "{error}"
    );
    assert!(!manager.path_for(&message, None).join(".git").exists());
}

#[tokio::test]
async fn failed_fetch_cannot_reuse_previous_checkout_ref() {
    let temp = tempfile::tempdir().unwrap();
    let (manager, mut message) = fixture(temp.path()).await;
    let old = manager.prepare(&message, &[], None, None).await.unwrap();
    File::create_new(common(&old).await.join("refs/forge-bot/checkout.lock")).unwrap();
    commit(temp.path(), "new head").await;
    git(temp.path(), &["update-server-info"]).await;

    message.number = Some(4);
    let error = manager
        .prepare(&message, &[], None, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("git fetch failed"), "{error}");
    assert!(!manager.path_for(&message, None).join(".git").exists());
}

#[tokio::test]
async fn tag_named_head_cannot_substitute_for_missing_remote_head() {
    let temp = tempfile::tempdir().unwrap();
    let remote = temp.path();
    let (manager, mut message) = fixture(remote).await;
    manager.prepare(&message, &[], None, None).await.unwrap();
    git(remote, &["push", ".", "refs/heads/trunk:refs/tags/HEAD"]).await;
    commit(remote, "new trunk").await;
    git(remote, &["symbolic-ref", "HEAD", "refs/heads/missing"]).await;
    git(remote, &["update-server-info"]).await;

    message.number = Some(4);
    assert!(manager.prepare(&message, &[], None, None).await.is_err());
    assert!(!manager.path_for(&message, None).join(".git").exists());
}

#[tokio::test]
async fn empty_remote_gets_unique_unborn_branches_even_after_previous_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let (manager, mut message) = fixture(temp.path()).await;
    manager.prepare(&message, &[], None, None).await.unwrap();
    git(temp.path(), &["update-ref", "-d", "refs/heads/trunk"]).await;
    git(temp.path(), &["update-server-info"]).await;
    let mut branches = HashSet::new();
    for number in [4, 5] {
        message.number = Some(number);
        let dir = manager.prepare(&message, &[], None, None).await.unwrap();
        let branch = git(&dir, &["symbolic-ref", "HEAD"]).await;
        assert!(branch.starts_with("refs/heads/forge-bot/"));
        assert!(branches.insert(branch));
        assert!(
            run_git(
                &Executor::direct(),
                None,
                &dir,
                &["rev-parse", "--verify", "HEAD"]
            )
            .await
            .is_err()
        );
    }
}

#[tokio::test]
async fn managed_links_stay_absolute_when_git_prefers_relative_paths() {
    let temp = tempfile::tempdir().unwrap();
    let (manager, mut message) = fixture(temp.path()).await;
    let first = manager.prepare(&message, &[], None, None).await.unwrap();
    git(&first, &["config", "worktree.useRelativePaths", "true"]).await;
    message.number = Some(4);
    let second = manager.prepare(&message, &[], None, None).await.unwrap();
    assert_eq!(
        manager.prepare(&message, &[], None, None).await.unwrap(),
        second
    );
    age(&second).await;
    manager
        .retire_stale(Duration::from_secs(60), &HashSet::new())
        .unwrap()
        .unwrap()
        .purge()
        .unwrap();
    assert!(!second.exists());
}

#[tokio::test]
async fn interrupted_retirement_can_resume_after_restart() {
    let temp = tempfile::tempdir().unwrap();
    let (manager, message) = fixture(temp.path()).await;
    let dir = manager.prepare(&message, &[], None, None).await.unwrap();
    let root = open_directory(&manager.root).unwrap();
    let trash = WorkspaceTrash::get_or_create(&root).unwrap();
    let checkout = open_directory(&dir).unwrap();
    let link = worktree::Registration::open(&root, &checkout)
        .unwrap()
        .unwrap();
    link.stage(&trash, &dir, &checkout).unwrap();
    drop(link);
    drop(trash);
    manager
        .retire_stale(Duration::from_secs(60), &HashSet::new())
        .unwrap()
        .unwrap()
        .purge()
        .unwrap();
    assert_eq!(
        manager.prepare(&message, &[], None, None).await.unwrap(),
        dir
    );
}

#[tokio::test]
async fn failed_second_move_retries_only_the_original_unlocked_registration() {
    let temp = tempfile::tempdir().unwrap();
    let (manager, message) = fixture(temp.path()).await;
    let dir = manager.prepare(&message, &[], None, None).await.unwrap();
    let repo = common(&dir).await;
    let admin_path = PathBuf::from(git(&dir, &["rev-parse", "--absolute-git-dir"]).await);
    let mut other = message.clone();
    other.number = Some(4);
    let sibling = manager.prepare(&other, &[], None, None).await.unwrap();
    let sibling_admin = PathBuf::from(git(&sibling, &["rev-parse", "--absolute-git-dir"]).await);
    let root = open_directory(&manager.root).unwrap();
    let trash = WorkspaceTrash::get_or_create(&root).unwrap();
    let checkout = open_directory(&dir).unwrap();
    let link = worktree::Registration::open(&root, &checkout)
        .unwrap()
        .unwrap();
    let pending = link.stage(&trash, &dir, &checkout).unwrap();

    // Make the second rename fail without depending on host permissions.
    let saved = repo.join("saved");
    fs::rename(&admin_path, &saved).unwrap();
    assert!(link.finish(&trash, &pending).is_err());
    fs::rename(&saved, &admin_path).unwrap();
    drop(link);
    trash.purge().unwrap();
    let staged = manager.root.join(TRASH_DIR).join(pending);
    assert!(staged.join(".git").is_file());

    // A later lock and a substituted registration each prevent retry.
    let sweep = || {
        manager
            .retire_stale(Duration::from_secs(60), &HashSet::new())
            .unwrap()
            .unwrap()
            .purge()
            .unwrap()
    };
    fs::write(admin_path.join("locked"), "preserve").unwrap();
    sweep();
    assert!(admin_path.join("locked").is_file());
    assert!(staged.is_dir());
    fs::remove_file(admin_path.join("locked")).unwrap();
    fs::rename(&admin_path, &saved).unwrap();
    fs::rename(&sibling_admin, &admin_path).unwrap();
    sweep();
    assert!(admin_path.join("HEAD").is_file());
    assert!(staged.is_dir());
    fs::rename(&admin_path, &sibling_admin).unwrap();
    fs::rename(&saved, &admin_path).unwrap();
    let lock = worktree::lock(&repo).await.unwrap();
    sweep();
    assert!(admin_path.is_dir());
    drop(lock);

    // A job arriving before the next sweep must be able to recover too.
    assert_eq!(
        manager.prepare(&message, &[], None, None).await.unwrap(),
        dir
    );
    assert!(!staged.exists());
    assert_eq!(common(&sibling).await, repo);
    commit(&sibling, "still usable").await;
}

#[tokio::test]
async fn restart_after_both_moves_releases_pending_checkout_for_purge() {
    let temp = tempfile::tempdir().unwrap();
    let (manager, message) = fixture(temp.path()).await;
    let user = Some("worker");
    let dir = manager.prepare(&message, &[], None, user).await.unwrap();
    let repo = common(&dir).await;
    let root = open_directory(&manager.root).unwrap();
    let namespace = open_child_directory(&root, OsStr::new("worker")).unwrap();
    let trash = WorkspaceTrash::get_or_create(&root).unwrap();
    let checkout = open_directory(&dir).unwrap();
    let link = worktree::Registration::open(&namespace, &checkout)
        .unwrap()
        .unwrap();
    let pending = link.stage(&trash, &dir, &checkout).unwrap();
    link.finish(&trash, &pending).unwrap();
    // Recreate the instant before the checkout was released for purge.
    fs::rename(
        fs::read_link(directory_path(&checkout)).unwrap(),
        directory_path(&trash.0).join(pending),
    )
    .unwrap();
    drop(link);
    drop(trash);
    let sweep = || {
        manager
            .retire_stale(Duration::from_secs(60), &HashSet::new())
            .unwrap()
            .unwrap()
            .purge()
            .unwrap()
    };
    let lock = worktree::lock(&repo).await.unwrap();
    sweep();
    drop(lock);
    sweep();
    assert_eq!(
        fs::read_dir(manager.root.join(TRASH_DIR)).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn nested_worktree_from_another_repository_protects_only_its_parent() {
    let temp = tempfile::tempdir().unwrap();
    let (manager, mut message) = fixture(temp.path()).await;
    let parent = manager.prepare(&message, &[], None, None).await.unwrap();
    message.number = Some(4);
    let sibling = manager.prepare(&message, &[], None, None).await.unwrap();

    // The HTTP fixture's source repository has its own worktree registry.
    let nested = parent.join(".worktrees/dependency");
    git(
        temp.path(),
        &[
            "worktree",
            "add",
            "--detach",
            "--lock",
            nested.to_str().unwrap(),
        ],
    )
    .await;
    fs::write(nested.join("file"), "local edit").unwrap();
    std::os::unix::fs::symlink(&nested, sibling.join("shortcut")).unwrap();
    age(&parent).await;
    age(&sibling).await;
    manager
        .retire_stale(Duration::from_secs(60), &HashSet::new())
        .unwrap()
        .unwrap()
        .purge()
        .unwrap();

    assert!(!sibling.exists());
    assert_eq!(
        fs::read_to_string(nested.join("file")).unwrap(),
        "local edit"
    );
    assert_eq!(git(&nested, &["status", "--porcelain"]).await, "M file");
}
