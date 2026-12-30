use super::*;
use std::fs::{FileTimes, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::process::Command;

struct Fixture {
    base: tempfile::TempDir,
    root: PathBuf,
    proc: PathBuf,
    events: PathBuf,
    uid: u32,
    policy: Policy,
}

impl Fixture {
    fn new() -> Self {
        let base = tempfile::tempdir().unwrap();
        let uid = base.path().metadata().unwrap().uid();
        let root = base.path().join("tmp");
        let proc = base.path().join("proc");
        let group = base.path().join("groups/agent");
        for dir in [&root, &proc, &group] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::set_permissions(&root, Permissions::from_mode(0o1777)).unwrap();
        let events = group.join("cgroup.events");
        fs::write(&events, "populated 0\nfrozen 0\n").unwrap();
        let policy = Policy {
            groups: HashMap::from([(uid, group)]),
            ..Default::default()
        };
        Self {
            base,
            root,
            proc,
            events,
            uid,
            policy,
        }
    }

    fn run(&self, secs: u64) -> io::Result<usize> {
        self.policy
            .run(&self.root, self.uid, &self.proc, now(), secs)
    }

    fn candidate(&self, root: &File) -> Candidate<'_> {
        Candidate {
            proc: &self.proc,
            group: self.events.parent().unwrap(),
            uid: self.uid,
            mount: mount_id(root).unwrap(),
            cutoff: now(),
        }
    }

    fn file(&self, path: &str) -> PathBuf {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "keep").unwrap();
        path
    }
}

// Advancing the inspection clock also ages ctime, which utimensat can't set.
fn now() -> SystemTime {
    SystemTime::now() + Duration::from_secs(3600)
}

#[test]
fn expires_only_complete_trees_at_the_configured_cutoff() {
    let f = Fixture::new();
    let file = f.file("old");
    f.file("tree/a/b/file");
    f.file("tree/second");
    let accessed = f.file("accessed");
    let modified = f.file("mixed/modified");
    let sibling = f.file("mixed/stale");
    let clock = now();
    let cutoff = clock - Duration::from_secs(60);
    let recent = cutoff + Duration::from_nanos(1);
    File::open(&accessed)
        .unwrap()
        .set_times(FileTimes::new().set_accessed(recent))
        .unwrap();
    File::open(&modified).unwrap().set_modified(recent).unwrap();
    File::open(&file).unwrap().set_modified(cutoff).unwrap();
    let run = |secs| f.policy.run(&f.root, f.uid, &f.proc, clock, secs).unwrap();
    assert_eq!(run(0), 0);
    assert_eq!(run(604800), 0);
    assert_eq!(run(60), 2);
    assert!(!file.exists() && !f.root.join("tree").exists());
    assert!(accessed.exists() && modified.exists() && sibling.exists());
    assert_eq!(run(60), 0);
    assert_eq!(run(59), 2);
    assert_eq!(fs::read_dir(&f.root).unwrap().count(), 0);
}

#[test]
fn deep_trees_are_skipped_without_preventing_other_cleanup() {
    let f = Fixture::new();
    let nested = f.file(&format!("{}leaf", "dir/".repeat(MAX_DEPTH + 1)));
    let eligible = f.file("eligible");
    assert_eq!(f.run(60).unwrap(), 1);
    assert!(nested.exists() && !eligible.exists());
}

#[test]
fn old_mtime_and_atime_do_not_override_recent_status_change() {
    let f = Fixture::new();
    let path = f.file("changed");
    let old = SystemTime::UNIX_EPOCH;
    File::open(&path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(old).set_accessed(old))
        .unwrap();
    assert_eq!(f.run(7200).unwrap(), 0);
    assert!(path.is_file());
}

#[test]
fn excludes_humans_root_unknown_and_changed_accounts() {
    let f = Fixture::new();
    let mut config: Config = toml::from_str(
        r#"
        [forgejo]
        [users.worker]
        role = "default"
        host_user = "worker"
        [users.peer]
        role = "reviewer"
        host_user = "worker"
        [users.admin]
        role = "planner"
        host_user = "privileged"
        [users.person]
        role = "human"
        host_user = "human"
        [users.lead]
        role = "orchestrator"
        host_user = "human"
        [users.other]
        role = "human"
    "#,
    )
    .unwrap();
    let ids = Identities::resolve(&config, &[]).unwrap();
    config.executor.cgroup_root = f.base.path().join("groups");
    config.executor.passwd_file = f.base.path().join("passwd");
    let passwd = "worker:x:111:111::/home/worker:/bin/sh\nprivileged:x:0:0::/root:/bin/sh\nhuman:x:222:222::/home/person:/bin/sh\n";
    fs::write(&config.executor.passwd_file, passwd).unwrap();
    let executor = Executor::from_config(&config.executor).unwrap();
    let resolve = || Policy::resolve(&config, &executor, &ids).unwrap().groups;
    assert_eq!(
        resolve(),
        HashMap::from([(111, config.executor.cgroup_root.join("worker"))])
    );
    assert!(Policy::resolve(&config, &Executor::direct(), &ids).is_err());
    for changed in [
        passwd.replace("111", "333"),
        format!("{passwd}alias:x:111:111::/home/alias:/bin/sh\n"),
    ] {
        fs::write(&config.executor.passwd_file, changed).unwrap();
        assert!(resolve().is_empty());
    }
    let path = f.file("foreign");
    let policy = Policy {
        groups: resolve(),
        ..Default::default()
    };
    assert_eq!(policy.run(&f.root, f.uid, &f.proc, now(), 60).unwrap(), 0);
    assert!(path.exists());
}

#[test]
fn protects_managed_containers_aliases_and_uncreated_paths() {
    let mut f = Fixture::new();
    let alias = f.base.path().join("alias");
    symlink(f.root.join("home"), &alias).unwrap();
    for path in [
        "forge-bot-scratch/run/test",
        "state/nested/data",
        "legacy/other",
        "home/agent/worktree",
    ] {
        f.file(path);
    }
    f.policy.protected = vec![
        f.root.join("state/nested"),
        f.root.join("legacy/missing"),
        alias.join("agent"),
    ];
    f.file("unrelated");
    assert_eq!(f.run(60).unwrap(), 1);
    assert!(!f.root.join("unrelated").exists());
    assert_eq!(fs::read_dir(&f.root).unwrap().count(), 4);
    f.policy.protected.push(f.root.clone());
    assert!(f.run(60).is_err());
}

#[test]
fn rejects_unsafe_roots_and_other_owners() {
    let mut f = Fixture::new();
    let path = f.file("kept");
    let alias = f.base.path().join("link");
    symlink(&f.root, &alias).unwrap();
    assert!(f.policy.run(&alias, f.uid, &f.proc, now(), 60).is_err());
    assert!(
        f.policy
            .run(&f.root, f.uid + 1, &f.proc, now(), 60)
            .is_err()
    );
    f.policy.groups = HashMap::from([(f.uid + 1, f.events.parent().unwrap().to_owned())]);
    assert_eq!(f.run(60).unwrap(), 0);
    fs::set_permissions(&f.root, Permissions::from_mode(0o777)).unwrap();
    assert!(f.run(60).is_err());
    assert!(path.exists());
}

#[test]
fn defers_live_runs_git_and_idle_pooled_clients_until_the_account_is_idle() {
    let f = Fixture::new();
    let file = f.file("active");
    for events in [
        "populated 1\nfrozen 0",
        "unknown",
        "populated 0\npopulated 1",
    ] {
        fs::write(&f.events, events).unwrap();
        assert_eq!(f.run(60).unwrap(), 0);
    }
    fs::remove_file(&f.events).unwrap();
    assert_eq!(f.run(60).unwrap(), 0);
    fs::write(&f.events, "populated 0").unwrap();
    fs::create_dir(f.proc.join("123")).unwrap();
    assert!(f.run(60).is_err());
    let status = f.proc.join("123/status");
    fs::write(&status, "Uid: 111").unwrap();
    assert!(f.run(60).is_err());
    for name in ["agent", "git", "pi"] {
        fs::write(
            &status,
            format!("Name: {name}\nUid:\t777 {} 777 777\n", f.uid),
        )
        .unwrap();
        assert_eq!(f.run(60).unwrap(), 0);
        assert!(file.exists());
    }
    fs::remove_dir_all(f.proc.join("123")).unwrap();
    assert_eq!(f.run(60).unwrap(), 1);
}

#[test]
fn links_and_special_files_disqualify_the_entire_tree() {
    let f = Fixture::new();
    let outside = f.base.path().join("sentinel");
    fs::write(&outside, "outside").unwrap();
    symlink(&outside, f.root.join("symlink")).unwrap();
    fs::hard_link(&outside, f.root.join("hardlink")).unwrap();
    let sibling = f.file("nested/plain");
    symlink(&outside, f.root.join("nested/link")).unwrap();
    let _socket = UnixListener::bind(f.root.join("socket")).unwrap();
    rustix::fs::mkfifoat(rustix::fs::CWD, f.root.join("fifo"), Mode::RWXU).unwrap();
    f.file("eligible");
    assert_eq!(f.run(60).unwrap(), 1);
    assert!(sibling.exists() && !f.root.join("eligible").exists());
    assert_eq!(fs::read_dir(&f.root).unwrap().count(), 5);
    assert_eq!(fs::read_to_string(outside).unwrap(), "outside");
}

#[test]
fn staging_restores_replacements_and_rechecks_activity_and_descendants() {
    let f = Fixture::new();
    let root = open_directory(&f.root).unwrap();
    let stage = Stage::create(&root, f.uid).unwrap();
    let check = f.candidate(&root);
    let name = OsStr::new("candidate");
    let file = f.file("candidate");
    let entry = pin(&root, name, check.mount).unwrap();
    let outside = f.base.path().join("original");
    fs::rename(&file, &outside).unwrap();
    let remove = |entry| stage.remove(&root, name, entry, &check, 0);
    symlink(&outside, &file).unwrap();
    assert!(remove(&entry).is_err());
    assert!(file.is_symlink());
    fs::remove_file(&file).unwrap();
    fs::write(&file, "replacement").unwrap();
    assert!(remove(&entry).is_err());
    assert_eq!(fs::read_to_string(&file).unwrap(), "replacement");
    fs::remove_file(&file).unwrap();
    let child = f.file("candidate/child");
    let dir = pin(&root, name, check.mount).unwrap();
    assert!(check.stale_tree(&dir, 0, false).unwrap());
    fs::write(&f.events, "populated 1").unwrap();
    assert!(remove(&dir).is_err());
    fs::write(&f.events, "populated 0").unwrap();
    symlink(&outside, file.join("swap")).unwrap();
    assert!(remove(&dir).is_err());
    assert!(child.exists());
    assert_eq!(fs::read_to_string(outside).unwrap(), "keep");
}

#[test]
#[ignore = "requires a private mount namespace (unshare --map-root-user --mount)"]
fn nested_bind_mount_preserves_outside_sentinel_and_siblings() {
    let f = Fixture::new();
    let outside = f.base.path().join("outside");
    let mount = f.root.join("tree/mount");
    fs::create_dir_all(&mount).unwrap();
    fs::create_dir(&outside).unwrap();
    let sentinel = outside.join("sentinel");
    fs::write(&sentinel, "keep").unwrap();
    let sibling = f.file("tree/sibling");
    let other = f.file("other");
    assert!(
        Command::new("mount")
            .arg("--bind")
            .arg(&outside)
            .arg(&mount)
            .status()
            .unwrap()
            .success()
    );
    let result = f.run(60);
    assert!(
        Command::new("umount")
            .arg(&mount)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(result.unwrap(), 1);
    assert!(sibling.exists() && !other.exists());
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep");
}

#[test]
#[ignore = "requires two mapped UIDs and permission to chown in a private fixture"]
fn mixed_ownership_preserves_entire_directory() {
    let f = Fixture::new();
    let sibling = f.file("tree/sibling");
    let other = f.file("tree/other");
    let control = f.file("eligible");
    std::os::unix::fs::chown(&other, Some(f.uid + 1), None).unwrap();
    assert_ne!(
        other.metadata().unwrap().uid(),
        sibling.metadata().unwrap().uid()
    );
    assert_eq!(f.run(60).unwrap(), 1);
    assert!(other.exists() && sibling.exists() && !control.exists());
}

#[test]
#[ignore = "requires a private mount namespace (unshare --map-root-user --mount)"]
fn managed_bind_mount_also_protects_its_backing_container() {
    let f = Fixture::new();
    let managed = f.root.join("managed");
    check_managed_bind(f, &managed, &managed);
}

#[test]
#[ignore = "requires a private mount namespace (unshare --map-root-user --mount)"]
fn bind_below_workspace_protects_its_backing_container() {
    let f = Fixture::new();
    let workspace = f.base.path().join("workspace root");
    check_managed_bind(f, &workspace, &workspace.join("project"));
}

fn check_managed_bind(mut f: Fixture, protected: &Path, managed: &Path) {
    let sentinel = f.file("data/work/sentinel");
    let sibling = f.file("data/sibling");
    let control = f.file("eligible");
    fs::create_dir_all(managed).unwrap();
    f.policy.protected.push(protected.to_owned());
    assert!(
        Command::new("mount")
            .arg("--bind")
            .arg(f.root.join("data/work"))
            .arg(managed)
            .status()
            .unwrap()
            .success()
    );
    let result = f.run(60);
    let visible = fs::read_to_string(managed.join("sentinel"));
    assert!(
        Command::new("umount")
            .arg(managed)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(visible.unwrap(), "keep");
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep");
    assert_eq!(fs::read_to_string(sibling).unwrap(), "keep");
    assert!(!control.exists());
    assert_eq!(result.unwrap(), 1);
}

#[test]
fn process_appearing_after_initial_scan_prevents_commit() {
    let f = Fixture::new();
    let path = f.file("old");
    let _held_open = File::open(&path).unwrap();
    let root = open_directory(&f.root).unwrap();
    let check = f.candidate(&root);
    let stage = Stage::create(&root, f.uid).unwrap();
    let name = OsStr::new("old");
    let entry = pin(&root, name, check.mount).unwrap();
    assert!(check.idle().unwrap() && check.stale_tree(&entry, 0, false).unwrap());
    fs::create_dir(f.proc.join("123")).unwrap();
    fs::write(
        f.proc.join("123/status"),
        format!("Uid: 777 777 {} 777\n", f.uid),
    )
    .unwrap();
    assert!(idle(check.group).unwrap());
    assert!(stage.remove(&root, name, &entry, &check, 0).is_err());
    assert!(path.exists());
    fs::remove_file(f.proc.join("123/status")).unwrap();
    assert!(stage.remove(&root, name, &entry, &check, 0).is_err());
    assert!(path.exists());
    fs::remove_dir(f.proc.join("123")).unwrap();
    stage.remove(&root, name, &entry, &check, 0).unwrap();
    assert!(!path.exists());
}

#[test]
fn restart_retains_unverified_moves_and_unknown_entries_by_name() {
    let f = Fixture::new();
    f.file("original");
    let root = open_directory(&f.root).unwrap();
    let check = f.candidate(&root);
    let stage = Stage::create(&root, f.uid).unwrap();
    let path = f.root.join(&stage.name);
    let name = OsStr::new("original");
    let entry = pin(&root, name, check.mount).unwrap();
    let slot = stage.begin(&root, name, &entry, &check, 0).unwrap();
    let pending = path.join(&slot.id).join(name);
    // An old release could also leave an unmarked entry under a random name.
    let unknown = path.join(uuid::Uuid::new_v4().to_string());
    fs::create_dir(&unknown).unwrap();
    drop(slot);
    drop(stage);
    let control = f.file("other");
    assert_eq!(f.run(60).unwrap(), 1);
    assert!(!control.exists() && unknown.exists());
    assert_eq!(fs::read_to_string(&pending).unwrap(), "keep");
    assert_eq!(f.run(60).unwrap(), 0);
    assert!(pending.exists());
}

#[test]
fn restart_resumes_verified_parent_and_detached_child_after_partial_purge() {
    let f = Fixture::new();
    f.file("tree/done");
    f.file("tree/file");
    f.file("tree/detached/leaf");
    f.file("tree/remaining/leaf");
    let root = open_directory(&f.root).unwrap();
    let check = f.candidate(&root);
    let stage = Stage::create(&root, f.uid).unwrap();
    let path = f.root.join(&stage.name);
    let publish = |parent: &File, name: &str, depth| {
        let name = OsStr::new(name);
        let entry = pin(parent, name, check.mount).unwrap();
        let mut slot = stage.begin(parent, name, &entry, &check, depth).unwrap();
        stage
            .verify(&mut slot, name, &entry, &check, depth)
            .unwrap();
        (entry, path.join(slot.id).join(name))
    };
    let (tree, parent) = publish(&root, "tree", 0);
    let done = OsStr::new("done");
    stage
        .remove(
            &tree,
            done,
            &pin(&tree, done, check.mount).unwrap(),
            &check,
            1,
        )
        .unwrap();
    let (_, detached) = publish(&tree, "detached", 1);
    let (_, file) = publish(&tree, "file", 1);
    // A concurrent fork can keep the open file description alive until exec.
    // Keep a duplicate through the restart to model that window deterministically.
    let _inherited = stage.inherited_descriptor();
    // Another sweep cannot recover a live stage.
    f.run(60).unwrap();
    assert!(parent.join("remaining/leaf").exists() && detached.join("leaf").exists());
    drop(stage);
    fs::write(&f.events, "populated 1").unwrap();
    f.run(60).unwrap();
    assert!(parent.exists() && detached.exists() && file.exists());
    fs::write(&f.events, "populated 0").unwrap();
    // A newly touched descendant must defer this slot, independently
    // of the other verified move.
    let leaf = parent.join("remaining/leaf");
    File::open(&leaf).unwrap().set_modified(now()).unwrap();
    f.run(60).unwrap();
    assert!(leaf.exists() && !detached.exists() && !file.exists());
    File::open(&leaf)
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
    f.run(60).unwrap();
    assert!(!path.exists());
    assert_eq!(f.run(60).unwrap(), 0);
}

#[test]
fn restart_rejects_replacements_and_unsafe_staging_directories() {
    let f = Fixture::new();
    f.file("original");
    let root = open_directory(&f.root).unwrap();
    let check = f.candidate(&root);
    let stage = Stage::create(&root, f.uid).unwrap();
    let name = OsStr::new("original");
    let entry = pin(&root, name, check.mount).unwrap();
    let mut slot = stage.begin(&root, name, &entry, &check, 0).unwrap();
    stage.verify(&mut slot, name, &entry, &check, 0).unwrap();
    let path = f.root.join(&stage.name);
    let staged = path.join(slot.id).join(name);
    drop(stage);
    fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
    f.run(60).unwrap();
    assert!(staged.exists());
    fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
    fs::rename(&staged, f.base.path().join("outside")).unwrap();
    fs::write(&staged, "replacement").unwrap();
    f.run(60).unwrap();
    assert_eq!(fs::read_to_string(staged).unwrap(), "replacement");
}
