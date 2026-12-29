//! Private per-process scratch space. Only the leaf is writable by an agent.
//! A locked, gateway-owned sibling records the leaf identity for crash recovery.

use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::{AtFlags, Mode, RenameFlags, mkdirat, renameat_with, unlinkat};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use uuid::Uuid;

use super::HostAccount;
use crate::workspace::{
    directory_identity, directory_path, open_child_directory, open_directory,
    purge_scratch_contents,
};

pub(super) const ROOT: &str = "/tmp/forge-bot-scratch";
pub(super) const FALLBACK: &str = "/var/tmp/forge-bot-scratch";

// A full tmpfs can still allow mkdir and open, but fail the first write to
// the recovery record. Retry the whole allocation, never a launched command.
pub(super) fn with_space_fallback<T>(
    mut attempt: impl FnMut(&Path) -> io::Result<T>,
) -> io::Result<T> {
    attempt(Path::new(ROOT)).or_else(|error| {
        if !matches!(
            error.kind(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
        ) {
            return Err(error);
        }
        tracing::warn!(%error, root = ROOT, fallback = FALLBACK, "scratch storage exhausted");
        attempt(Path::new(FALLBACK)).map_err(|fallback| {
            io::Error::new(
                fallback.kind(),
                format!("{ROOT}: {error}; {FALLBACK}: {fallback}"),
            )
        })
    })
}

pub(super) fn verified_root(path: &Path, owner: u32) -> io::Result<File> {
    let parent = open_directory(path.parent().unwrap())?;
    let tmp = parent.metadata()?;
    if tmp.uid() != owner || (tmp.mode() & 0o022 != 0 && tmp.mode() & 0o1000 == 0) {
        return Err(io::Error::other("unsafe scratch parent"));
    }
    let name = path.file_name().unwrap();
    let root = match open_child_directory(&parent, name) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            publish_root(&parent, name, owner)?;
            open_child_directory(&parent, name)?
        }
        Err(error) => return Err(error),
    };
    let meta = root.metadata()?;
    let mode = meta.mode() & 0o7777;
    if meta.uid() != owner || mode != 0o711 {
        return Err(io::Error::other(format!(
            "expected UID {owner} and mode 0711, found UID {} and mode {mode:04o}",
            meta.uid()
        )));
    }
    Ok(root)
}

// UMask=0077 strips the search bits. Finish initialization under a unique
// name, then publish without replacing another caller's root or a conflict.
fn publish_root(parent: &File, name: &std::ffi::OsStr, owner: u32) -> io::Result<()> {
    let staging = format!(".forge-bot-scratch-{}", Uuid::new_v4());
    let staging = staging.as_str();
    mkdirat(parent, staging, Mode::RWXU)?;
    let result = (|| -> io::Result<()> {
        let dir = open_child_directory(parent, staging.as_ref())?;
        if dir.metadata()?.uid() != owner {
            return Err(io::Error::other(
                "cannot create scratch root as gateway owner",
            ));
        }
        dir.set_permissions(Permissions::from_mode(0o711))?;
        renameat_with(parent, staging, parent, name, RenameFlags::NOREPLACE)?;
        Ok(())
    })();
    if let Err(error) = result {
        unlinkat(parent, staging, AtFlags::REMOVEDIR)?;
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Record {
    group: PathBuf,
    identity: (u64, u64),
    uid: u32,
}

pub(super) struct Scratch {
    root: File,
    name: String,
    identity: (u64, u64),
    uid: u32,
    // Held from before launch through purge, even while the cgroup is empty.
    lease: Option<File>,
    test_root: Option<PathBuf>,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Never use a recursive TempDir destructor on unverified contents.
        if let Some(path) = &self.test_root
            && let Err(error) = fs::remove_dir(path)
        {
            tracing::warn!(%error, path = %path.display(), "failed to remove direct scratch parent");
        }
    }
}

impl Scratch {
    pub(super) fn create(
        command: &mut Command,
        owner: Option<(&HostAccount, &Path)>,
    ) -> io::Result<Self> {
        if owner.is_some() {
            with_space_fallback(|path| {
                Self::create_in(command, verified_root(path, 0)?, path, owner)
            })
        } else {
            let dir = tempfile::Builder::new()
                .prefix("forge-bot-test-")
                .tempdir_in("/tmp")?;
            Self::create_in(command, open_directory(dir.path())?, &dir.keep(), None)
        }
    }

    fn create_in(
        command: &mut Command,
        root: File,
        path: &Path,
        owner: Option<(&HostAccount, &Path)>,
    ) -> io::Result<Self> {
        let name = match owner {
            Some((_, group)) => group.file_name().unwrap().to_string_lossy().into_owned(),
            None => format!("run-{}", Uuid::new_v4()),
        };
        let mut scratch = Self {
            root,
            name,
            identity: (0, 0),
            uid: 0,
            lease: None,
            test_root: owner.is_none().then(|| path.to_owned()),
        };
        mkdirat(&scratch.root, scratch.name.as_str(), Mode::RWXU)?;
        if let Err(error) = scratch.prepare(owner) {
            // No command has been launched. Only undo our own creations.
            if scratch.lease.is_some() {
                let _ = unlinkat(&scratch.root, scratch.marker(), AtFlags::empty());
            }
            let _ = unlinkat(&scratch.root, scratch.name.as_str(), AtFlags::REMOVEDIR);
            return Err(error);
        }
        let leaf = path.join(&scratch.name);
        for key in ["TMPDIR", "TMP", "TEMP"] {
            command.env(key, &leaf);
        }
        Ok(scratch)
    }

    fn marker(&self) -> String {
        format!("{}.json", self.name)
    }

    fn prepare(&mut self, owner: Option<(&HostAccount, &Path)>) -> io::Result<()> {
        let dir = open_child_directory(&self.root, self.name.as_ref())?;
        let meta = dir.metadata()?;
        self.identity = directory_identity(&meta);
        self.uid = meta.uid();
        dir.set_permissions(Permissions::from_mode(0o700))?;
        if let Some((account, group)) = owner {
            let lease = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(directory_path(&self.root).join(self.marker()))?;
            let lease = self.lease.insert(lease);
            lease.try_lock()?;
            self.uid = account.uid;
            serde_json::to_writer(
                lease,
                &Record {
                    group: group.to_owned(),
                    identity: self.identity,
                    uid: self.uid,
                },
            )?;
            fchown(&dir, Some(account.uid), Some(account.gid))?;
        }
        Ok(())
    }

    fn purge(self) -> io::Result<()> {
        let dir = open_child_directory(&self.root, self.name.as_ref())?;
        let meta = dir.metadata()?;
        if directory_identity(&meta) != self.identity || meta.uid() != self.uid {
            return Err(io::Error::other("scratch directory replaced"));
        }
        purge_scratch_contents(&dir)?;
        unlinkat(&self.root, self.name.as_str(), AtFlags::REMOVEDIR)?;
        if self.lease.is_some() {
            unlinkat(&self.root, self.marker(), AtFlags::empty())?;
        }
        Ok(())
    }
}

fn empty(group: &Path) -> io::Result<bool> {
    Ok(fs::read_to_string(group.join("cgroup.events"))?
        .lines()
        .any(|line| line == "populated 0"))
}

pub(super) fn cleanup(group: Option<&Path>, scratch: Option<Scratch>) -> io::Result<()> {
    if let Some(group) = group {
        // cgroup.kill is asynchronous. Keep both the cgroup and the record
        // for startup recovery if we cannot prove all descendants exited.
        for _ in 0..40 {
            if empty(group)? {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if !empty(group)? {
            return Err(io::Error::other("run cgroup still populated"));
        }
    }
    if let Some(scratch) = scratch {
        scratch.purge()?;
    }
    if let Some(group) = group {
        fs::remove_dir(group)?;
    }
    Ok(())
}

/// Validate storage before admitting jobs. Recover both locations even if
/// space on the primary has become available again since the last launch.
pub(super) fn initialize(groups: PathBuf) -> crate::error::Result<()> {
    with_space_fallback(|path| writable_root(path, 0)).map_err(|error| {
        crate::error::BotError::Config(format!("cannot use scratch root {ROOT}: {error}"))
    })?;
    tokio::task::spawn_blocking(move || {
        for path in [ROOT, FALLBACK].map(Path::new) {
            if let Err(error) = recover_root(path, &groups) {
                tracing::warn!(%error, path = %path.display(), "scratch recovery failed");
            }
        }
    });
    Ok(())
}

fn writable_root(path: &Path, owner: u32) -> io::Result<File> {
    let root = verified_root(path, owner)?;
    let probe = format!(".probe-{}", Uuid::new_v4());
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory_path(&root).join(&probe))?;
    unlinkat(&root, probe.as_str(), AtFlags::empty())?;
    file.write_all(b"x")?;
    Ok(root)
}

fn recover_root(path: &Path, groups: &Path) -> io::Result<()> {
    // Do not provision an unused fallback just for recovery.
    if let Err(error) = path.symlink_metadata() {
        return match error.kind() {
            io::ErrorKind::NotFound => Ok(()),
            _ => Err(error),
        };
    }
    recover_in(verified_root(path, 0)?, groups)
}

fn recover_in(root: File, groups: &Path) -> io::Result<()> {
    for entry in fs::read_dir(directory_path(&root))? {
        let entry = entry?;
        let file = entry.file_name();
        let Some(name) = file.to_str().and_then(|s| s.strip_suffix(".json")) else {
            continue;
        };
        if !name
            .strip_prefix("run-")
            .is_some_and(|id| Uuid::parse_str(id).is_ok())
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        if let Err(error) = recover_one(&root, groups, name) {
            tracing::warn!(%error, name, "skipping abandoned scratch directory");
        }
    }
    Ok(())
}

fn recover_one(root: &File, groups: &Path, name: &str) -> io::Result<()> {
    let lease = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory_path(root).join(format!("{name}.json")))?;
    let meta = lease.metadata()?;
    if meta.uid() != root.metadata()?.uid() || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        return Err(io::Error::other("unsafe scratch record"));
    }
    // The launcher creates the record before locking and writing it.
    if meta.len() == 0 {
        return Ok(());
    }
    match lease.try_lock() {
        Err(fs::TryLockError::WouldBlock) => return Ok(()),
        Err(fs::TryLockError::Error(e)) => return Err(e),
        Ok(()) => {}
    }
    let record: Record = serde_json::from_reader(&lease)?;
    let group = &record.group;
    if group.file_name() != Some(name.as_ref())
        || group.parent().and_then(Path::parent) != Some(groups)
        || !empty(group)?
    {
        return Err(io::Error::other("cannot verify inactive cgroup"));
    }
    let scratch = Scratch {
        root: root.try_clone()?,
        name: name.into(),
        identity: record.identity,
        uid: record.uid,
        lease: Some(lease),
        test_root: None,
    };
    scratch.purge()?;
    fs::remove_dir(group)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::{ExecSpec, Executor, Prepared};
    use std::os::unix::fs::symlink;

    fn child(script: &str, outside: &Path) -> (Prepared, PathBuf) {
        let prepared = Executor::direct()
            .command(&ExecSpec {
                program: "/bin/sh".into(),
                args: vec!["-ec".into(), script.into()],
                env: ["TMPDIR", "TMP", "TEMP"]
                    .map(|k| (k.into(), outside.display().to_string()))
                    .into(),
                ..Default::default()
            })
            .unwrap();
        let scratch = prepared.guard.scratch.as_ref().unwrap();
        let path = scratch.test_root.as_ref().unwrap().join(&scratch.name);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o700);
        (prepared, path)
    }

    async fn wait_for(path: &Path, exists: bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while path.exists() != exists {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn simultaneous_runs_isolate_scratch_and_reclaim_on_exit() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("session"), "keep").unwrap();
        let script = r#"mkdir "$TMPDIR/sub"; echo a > "$TMP/sub/a"; echo b > "$TEMP/sub/b""#;
        let (mut first, a) = child(script, outside.path());
        let (mut second, b) = child(&format!("{script}; exit 7"), outside.path());
        assert_ne!(a, b);
        let (left, right) = tokio::join!(first.command.status(), second.command.status());
        assert!(left.unwrap().success());
        assert_eq!(right.unwrap().code(), Some(7));
        for path in [&a, &b] {
            assert!(path.join("sub/a").is_file() && path.join("sub/b").is_file());
        }
        drop(first);
        wait_for(&a, false).await;
        assert!(b.is_dir());
        drop(second);
        wait_for(&b, false).await;
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
        assert!(outside.path().join("session").is_file());
    }

    #[tokio::test]
    async fn failed_spawn_timeout_and_cancel_release_scratch() {
        let outside = tempfile::tempdir().unwrap();
        let (mut failed, path) = child("true", outside.path());
        failed.command.current_dir(path.join("missing"));
        assert!(failed.command.spawn().is_err());
        drop(failed);
        wait_for(&path, false).await;

        for cancel in [false, true] {
            let (mut prepared, path) = child(
                r#"echo ready > "$TMP/ready"; exec sleep 60"#,
                outside.path(),
            );
            let run = async move {
                let _guard = prepared.guard;
                prepared.command.status().await.unwrap()
            };
            if cancel {
                let task = tokio::spawn(run);
                wait_for(&path.join("ready"), true).await;
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                assert!(
                    tokio::time::timeout(Duration::from_millis(100), run)
                        .await
                        .is_err()
                );
            }
            wait_for(&path, false).await;
        }
    }

    #[test]
    fn runtime_shutdown_finishes_scratch_cleanup() {
        let outside = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let path = runtime.block_on(async {
            let (prepared, path) = child("true", outside.path());
            fs::write(path.join("scratch"), "data").unwrap();
            drop(prepared);
            path
        });
        drop(runtime);
        assert!(!path.parent().unwrap().exists());

        // Force the cancellation path deterministically. A handle can outlive
        // its runtime, which now discards every submitted blocking task.
        let (prepared, path) = child("true", outside.path());
        {
            let _entered = handle.enter();
            drop(prepared);
        }
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn only_storage_exhaustion_retries_scratch_allocation() {
        for errno in [libc::ENOSPC, libc::EDQUOT, libc::EACCES, libc::EIO] {
            let mut attempts = Vec::new();
            let result = with_space_fallback(|path| {
                attempts.push(path.to_owned());
                Err::<(), _>(io::Error::from_raw_os_error(errno))
            });
            let error = result.unwrap_err();
            if matches!(errno, libc::ENOSPC | libc::EDQUOT) {
                assert_eq!(attempts, [Path::new(ROOT), Path::new(FALLBACK)]);
                assert!(error.to_string().contains(FALLBACK));
            } else {
                assert_eq!(attempts, [Path::new(ROOT)]);
                assert_eq!(error.raw_os_error(), Some(errno));
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires unshare and permission to mount private tmpfs filesystems"]
    async fn full_tmpfs_retries_record_write_and_recovers_fallback() {
        // Run in a fresh mount namespace with a one-page, full /tmp. The
        // tmpfs can create directories and files but cannot write a lease.
        const CHILD: &str = "FORGE_BOT_TEST_FULL_TMPFS";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new("unshare")
                .args(["--map-root-user", "--mount", "sh", "-ec"])
                .arg(
                    r#"
                    mount -t tmpfs -o size=4k tmpfs /tmp
                    mount -t tmpfs tmpfs /var/tmp
                    exec "$@"
                "#,
                )
                .arg("sh")
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    std::thread::current().name().unwrap(),
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let mut fill = tempfile::tempfile_in("/tmp").unwrap();
        fill.write_all(b"full").unwrap();
        let groups = tempfile::tempdir_in("/var/tmp").unwrap();
        let groups = groups.path();
        let name = format!("run-{}", Uuid::new_v4());
        let group = groups.join("agent").join(&name);
        fs::create_dir_all(&group).unwrap();
        fs::write(group.join("cgroup.events"), "populated 0\n").unwrap();
        let account = HostAccount {
            name: "agent".into(),
            uid: 0,
            gid: 0,
            home: groups.into(),
        };
        let mut command = Command::new("/bin/sh");
        initialize(groups.into()).unwrap();
        assert!(Path::new(FALLBACK).is_dir());
        let scratch = Scratch::create(&mut command, Some((&account, &group))).unwrap();
        let leaf = Path::new(FALLBACK).join(&name);
        assert_eq!(fs::read_dir(ROOT).unwrap().count(), 0);
        let script = r#"test "$TMP" = "$TEMP"; test "$TMP" = "$TMPDIR"; echo ok >"$TMPDIR/result""#;
        assert!(
            command
                .args(["-ec", script])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(leaf.join("result").is_file());

        // Simulate restart after /tmp has space again.
        drop(scratch);
        drop(fill);
        initialize(groups.into()).unwrap();
        wait_for(&Path::new(FALLBACK).join(format!("{name}.json")), false).await;
        assert!(!leaf.exists());
        let scratch = Scratch::create(&mut command, Some((&account, &group))).unwrap();
        assert!(Path::new(ROOT).join(name).is_dir());
        scratch.purge().unwrap();
    }

    #[test]
    fn concurrent_first_use_under_service_umask() {
        // umask is process-wide. Isolate the service setting from other tests.
        const CHILD: &str = "FORGE_BOT_TEST_SCRATCH_UMASK";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new("/bin/sh")
                .args(["-c", r#"umask 077; exec "$@""#, "sh"])
                .arg(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg(std::thread::current().name().unwrap())
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let parent = tempfile::tempdir().unwrap();
        let uid = parent.path().metadata().unwrap().uid();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for _ in 0..8 {
                workers.push(scope.spawn(|| {
                    (0..100)
                        .map(|round| {
                            let path = parent.path().join(round.to_string());
                            barrier.wait();
                            verified_root(&path, uid).and_then(|root| root.metadata())
                        })
                        .collect::<Vec<_>>()
                }));
            }
            for worker in workers {
                for meta in worker.join().unwrap() {
                    assert_eq!(meta.unwrap().mode() & 0o7777, 0o711);
                }
            }
        });
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 100);
    }

    #[test]
    fn startup_rejects_existing_private_directory_without_changing_it() {
        let parent = tempfile::tempdir().unwrap();
        let uid = parent.path().metadata().unwrap().uid();
        let path = parent.path().join("root");
        let root = writable_root(&path, uid).unwrap();
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
        root.set_permissions(Permissions::from_mode(0o700)).unwrap();
        fs::write(path.join("keep"), "user data").unwrap();
        let error = writable_root(&path, uid).unwrap_err();
        assert!(error.to_string().contains("mode 0700"));
        assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o700);
        assert_eq!(fs::read_to_string(path.join("keep")).unwrap(), "user data");
    }

    #[test]
    fn rejects_symlink_and_writable_root() {
        let parent = tempfile::tempdir().unwrap();
        let uid = parent.path().metadata().unwrap().uid();
        let path = parent.path().join("root");
        symlink(parent.path(), &path).unwrap();
        assert!(verified_root(&path, uid).is_err());
        fs::remove_file(&path).unwrap();
        let root = verified_root(&path, uid).unwrap();
        verified_root(&path, uid).unwrap();
        root.set_permissions(Permissions::from_mode(0o777)).unwrap();
        assert!(verified_root(&path, uid).is_err());
    }

    fn owned_scratch(command: &mut Command, parent: &Path, group: &Path) -> Scratch {
        let meta = parent.metadata().unwrap();
        let account = HostAccount {
            uid: meta.uid(),
            gid: meta.gid(),
            name: "agent".into(),
            home: parent.into(),
        };
        let path = parent.join("root");
        Scratch::create_in(
            command,
            verified_root(&path, account.uid).unwrap(),
            &path,
            Some((&account, group)),
        )
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "run under systemd-run --user --pipe --wait -p Delegate=yes"]
    async fn delegated_cgroup_stops_descendants_before_cleanup() {
        use crate::executor::{RunGuard, place_in_cgroup};
        let current = fs::read_to_string("/proc/self/cgroup").unwrap();
        let base = current.trim().strip_prefix("0::/").unwrap();
        let group = Path::new("/sys/fs/cgroup")
            .join(base)
            .join(format!("run-{}", Uuid::new_v4()));
        fs::create_dir(&group).unwrap();
        let parent = tempfile::tempdir().unwrap();
        let mut command = Command::new("/bin/sh");
        let scratch = owned_scratch(&mut command, parent.path(), &group);
        let path = parent.path().join("root").join(&scratch.name);
        let guard = RunGuard {
            cgroup: Some(group.clone()),
            thread: None,
            scratch: Some(scratch),
        };
        let procs =
            std::ffi::CString::new(group.join("cgroup.procs").as_os_str().as_encoded_bytes())
                .unwrap();
        // SAFETY: only the executor's async-signal-safe placement runs after fork.
        unsafe {
            command.pre_exec(move || place_in_cgroup(&procs));
        }
        assert!(
            command
                .args(["-ec", r#"sleep 30 & echo $! > "$TMPDIR/pid""#])
                .status()
                .await
                .unwrap()
                .success()
        );
        let meta = path.metadata().unwrap();
        let account = parent.path().metadata().unwrap();
        assert_eq!(
            (meta.uid(), meta.gid(), meta.mode() & 0o777),
            (account.uid(), account.gid(), 0o700)
        );
        assert!(path.join("pid").exists());
        assert!(!empty(&group).unwrap());
        drop(guard);
        wait_for(&group, false).await;
        assert!(!path.exists());
    }

    #[test]
    fn restart_requires_unlocked_record_empty_group_and_original_leaf() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("root");
        let groups = parent.path().join("groups");
        let name = format!("run-{}", Uuid::new_v4());
        let group = groups.join("agent").join(&name);
        fs::create_dir_all(&group).unwrap();
        let events = group.join("cgroup.events");
        fs::write(&events, "populated 0\n").unwrap();
        let scratch = owned_scratch(&mut Command::new("true"), parent.path(), &group);
        let leaf = root.join(&name);
        let sentinel = parent.path().join("checkout");
        fs::create_dir(&sentinel).unwrap();
        fs::write(sentinel.join("keep"), "keep").unwrap();
        symlink(&sentinel, leaf.join("link")).unwrap();
        let scan = || recover_in(open_directory(&root).unwrap(), &groups).unwrap();
        scan();
        assert!(leaf.exists(), "the launcher still holds its lock");
        drop(scratch);
        fs::write(&events, "populated 1\n").unwrap();
        scan();
        assert!(leaf.exists());
        fs::write(&events, "populated 0\n").unwrap();
        let original = root.join("original");
        fs::rename(&leaf, &original).unwrap();
        symlink(&sentinel, &leaf).unwrap();
        scan();
        assert!(leaf.is_symlink());
        fs::remove_file(&leaf).unwrap();
        fs::create_dir(&leaf).unwrap();
        fs::write(leaf.join("keep"), "keep").unwrap();
        scan();
        assert!(leaf.join("keep").exists());
        fs::rename(&leaf, root.join("replacement")).unwrap();
        fs::rename(&original, &leaf).unwrap();
        // Concurrent test forks may briefly inherit the lease until exec.
        for _ in 0..100 {
            scan();
            if !leaf.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!leaf.exists());
        assert!(!root.join(format!("{name}.json")).exists());
        assert!(sentinel.join("keep").exists());
    }

    #[test]
    #[ignore = "requires unshare --map-root-user --mount"]
    fn scratch_skips_nested_bind_mount() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep"), "keep").unwrap();
        let (mut prepared, path) = child("true", outside.path());
        let nested = path.join("mount");
        fs::create_dir(&nested).unwrap();
        assert!(
            std::process::Command::new("mount")
                .arg("--bind")
                .arg(outside.path())
                .arg(&nested)
                .status()
                .unwrap()
                .success()
        );
        let result = prepared.guard.scratch.take().unwrap().purge();
        assert!(
            std::process::Command::new("umount")
                .arg(&nested)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EXDEV));
        assert!(outside.path().join("keep").exists());
        fs::remove_dir(nested).unwrap();
        fs::remove_dir(&path).unwrap();
        fs::remove_dir(path.parent().unwrap()).unwrap();
    }
}
