//! Scratch for one logical agent conversation. The gateway owns the parent
//! and lease. Only the 0700 leaf belongs to the agent.
use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::PathBuf;

use rustix::fs::{AtFlags, Mode, mkdirat, unlinkat};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{HostAccount, scratch};
use crate::workspace::{
    directory_identity, directory_path, open_child_directory, purge_scratch_contents,
};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Record {
    instance: Uuid,
    pub key: String,
    pub uid: u32,
    identity: (u64, u64),
    pub(super) generation: Uuid,
    revision: Uuid,
}

impl Record {
    fn leaf_name(&self) -> String {
        format!("scratch-{}", self.generation)
    }
}

#[derive(Debug)]
pub(crate) struct Lease {
    pub(super) record: Record,
    leaf: File,
    _lock: Locked,
}

// A concurrently forked, unrelated child can briefly inherit a close-on-exec
// descriptor. Release the lock explicitly when its gateway owner finishes.
#[derive(Debug)]
struct Locked(File);

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[derive(Clone)]
pub(crate) struct Storage {
    pub instance: Uuid,
    pub path: PathBuf,
    pub owner: u32,
}

// Hash only normalized endpoint identities, never tokens or URL credentials.
// Loopback API endpoints may front different public Forgejo installations.
pub(crate) fn instance(
    forges: &crate::config::Forges,
    kind: crate::location::ForgeKind,
) -> Option<Uuid> {
    use crate::location::ForgeKind;
    fn endpoint(value: &str) -> Option<String> {
        let url = url::Url::parse(value).ok()?;
        if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
            return None;
        }
        Some(format!(
            "{}{}",
            url.origin().ascii_serialization(),
            url.path().trim_end_matches('/')
        ))
    }
    let (api, web) = match kind {
        ForgeKind::Forgejo | ForgeKind::Gitea => {
            let cfg = forges.forgejo.as_ref()?;
            (cfg.base_url.as_str(), cfg.web_base())
        }
        ForgeKind::GitHub => {
            let base = &forges.github.as_ref()?.base_url;
            let api = if base.is_empty() {
                "https://api.github.com"
            } else {
                base
            };
            (api, api)
        }
        ForgeKind::GitLab => {
            let base = &forges.gitlab.as_ref()?.base_url;
            let api = if base.is_empty() {
                "https://gitlab.com"
            } else {
                base
            };
            (api, api)
        }
        ForgeKind::Unknown => return None,
    };
    let identity = format!("{}\0{}", endpoint(api)?, endpoint(web)?);
    Some(Uuid::new_v5(&Uuid::NAMESPACE_URL, identity.as_bytes()))
}

pub(crate) fn locations(instance: Uuid) -> [Storage; 2] {
    [scratch::ROOT, scratch::FALLBACK].map(|path| Storage {
        instance,
        path: path.into(),
        owner: 0,
    })
}

pub(super) fn acquire(instance: Uuid, key: &str, account: &HostAccount) -> io::Result<Lease> {
    // A thread allocated during a space shortage stays on that filesystem.
    for storage in locations(instance) {
        if storage.marker_exists(key)? {
            return storage.acquire(key, account);
        }
    }
    scratch::with_space_fallback(|path| {
        let storage = Storage {
            instance,
            path: path.into(),
            owner: 0,
        };
        let result = storage.acquire(key, account);
        // Once a marker has been published, even an allocation failure
        // updating its revision must not split this thread across roots.
        if let Err(error) = result {
            if storage.marker_exists(key)? {
                return Err(io::Error::other(error));
            }
            return Err(error);
        }
        result
    })
}

fn marker(root: &File, name: &str) -> PathBuf {
    directory_path(root).join(format!("{name}.json"))
}

impl Storage {
    fn marker_exists(&self, key: &str) -> io::Result<bool> {
        self.path
            .join(format!("{}.json", self.name(key)))
            .try_exists()
    }

    fn root(&self) -> io::Result<File> {
        scratch::verified_root(&self.path, self.owner)
    }

    fn name(&self, key: &str) -> String {
        format!(
            "thread-{}-{}",
            self.instance,
            Uuid::new_v5(&self.instance, key.as_bytes())
        )
    }

    fn check_file(&self, file: &File) -> io::Result<()> {
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != self.owner
            || meta.nlink() != 1
            || meta.mode() & 0o077 != 0
        {
            return Err(io::Error::other("unsafe thread lease"));
        }
        Ok(())
    }

    // The lock inode stays fixed while the JSON snapshot is atomically
    // replaced. Shared holders include idle Pi clients. Cleanup never waits
    // for one of them while holding the queue's admission mutex.
    fn lock(&self, root: &File, name: &str, shared: bool) -> io::Result<Locked> {
        loop {
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(directory_path(root).join(format!("{name}.lock")))?;
            if shared {
                file.lock_shared()?;
            } else {
                file.try_lock()?;
            }
            let lock = Locked(file);
            if lock.0.metadata()?.nlink() == 0 {
                // A purge finished while we waited. Reopen the current lock.
                continue;
            }
            self.check_file(&lock.0)?;
            if lock.0.metadata()?.len() != 0 {
                return Err(io::Error::other("unexpected thread lock contents"));
            }
            return Ok(lock);
        }
    }

    fn read(&self, root: &File, name: &str) -> io::Result<Option<Record>> {
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(marker(root, name))
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        self.check_file(&file)?;
        if file.metadata()?.len() == 0 {
            return Ok(None);
        }
        let record: Record = serde_json::from_reader(file)?;
        if record.instance != self.instance || self.name(&record.key) != name {
            return Err(io::Error::other("thread lease name mismatch"));
        }
        Ok(Some(record))
    }

    fn publish(root: &File, name: &str, record: &Record) -> io::Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(directory_path(root))?;
        tmp.write_all(&serde_json::to_vec(record)?)?;
        tmp.persist(marker(root, name)).map_err(|e| e.error)?;
        Ok(())
    }

    fn verified_leaf(root: &File, record: &Record) -> io::Result<File> {
        let leaf = open_child_directory(root, record.leaf_name().as_ref())?;
        let meta = leaf.metadata()?;
        if directory_identity(&meta) != record.identity || meta.uid() != record.uid {
            return Err(io::Error::other("thread scratch replaced"));
        }
        Ok(leaf)
    }

    fn existing(
        &self,
        root: &File,
        name: &str,
        key: &str,
        uid: u32,
    ) -> io::Result<Option<(Record, File)>> {
        let Some(record) = self.read(root, name)? else {
            return Ok(None);
        };
        if record.key != key || record.uid != uid {
            return Err(io::Error::other("thread scratch owner changed"));
        }
        match Self::verified_leaf(root, &record) {
            Ok(leaf) => Ok(Some((record, leaf))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn acquire(&self, key: &str, account: &HostAccount) -> io::Result<Lease> {
        let root = self.root()?;
        let name = self.name(key);
        loop {
            let lock = self.lock(&root, &name, true)?;
            if let Some((mut record, leaf)) = self.existing(&root, &name, key, account.uid)? {
                // A closure request may be in flight. Each successful lease
                // invalidates its snapshot, even when reusing a pooled mount.
                record.revision = Uuid::new_v4();
                Self::publish(&root, &name, &record)?;
                leaf.set_permissions(Permissions::from_mode(0o700))?;
                return Ok(Lease {
                    leaf,
                    record,
                    _lock: lock,
                });
            }
            drop(lock);
            // An empty marker or a missing leaf can survive interruption.
            // Recheck exclusively and never adopt an unverified directory.
            let _exclusive = self.lock(&root, &name, false)?;
            if self.existing(&root, &name, key, account.uid)?.is_none() {
                let mut record = Record {
                    instance: self.instance,
                    key: key.into(),
                    uid: account.uid,
                    generation: Uuid::new_v4(),
                    revision: Uuid::new_v4(),
                    identity: (0, 0),
                };
                let leaf_name = record.leaf_name();
                mkdirat(&root, leaf_name.as_str(), Mode::RWXU)?;
                let mut prepare = || -> io::Result<()> {
                    let leaf = open_child_directory(&root, leaf_name.as_ref())?;
                    record.identity = directory_identity(&leaf.metadata()?);
                    leaf.set_permissions(Permissions::from_mode(0o700))?;
                    fchown(&leaf, Some(account.uid), Some(account.gid))?;
                    Self::publish(&root, &name, &record)
                };
                if let Err(error) = prepare() {
                    unlinkat(&root, leaf_name.as_str(), AtFlags::REMOVEDIR)?;
                    return Err(error);
                }
            }
        }
    }

    pub fn records(&self, key: Option<&str>) -> io::Result<Vec<Record>> {
        if !self.path.try_exists()? {
            return Ok(Vec::new());
        }
        let root = self.root()?;
        let mut records = Vec::new();
        let mut inspect = |name: &str| {
            let snapshot = || -> io::Result<Option<Record>> {
                if !marker(&root, name).try_exists()? {
                    return Ok(None);
                }
                let _lock = self.lock(&root, name, false)?;
                self.read(&root, name)
            };
            match snapshot() {
                Ok(Some(record)) => records.push(record),
                Ok(None) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => tracing::warn!(%error, name, "skipping thread scratch"),
            }
        };
        if let Some(key) = key {
            inspect(&self.name(key));
        } else {
            let prefix = format!("thread-{}-", self.instance);
            for item in fs::read_dir(directory_path(&root))? {
                let item = item?.file_name();
                if let Some(name) = item.to_str().and_then(|s| s.strip_suffix(".json"))
                    && name
                        .strip_prefix(&prefix)
                        .is_some_and(|id| Uuid::parse_str(id).is_ok())
                {
                    inspect(name);
                }
            }
        }
        Ok(records)
    }

    pub fn claim(&self, record: &Record) -> io::Result<impl FnOnce() -> io::Result<()> + use<>> {
        let root = self.root()?;
        let name = self.name(&record.key);
        let lock = self.lock(&root, &name, false)?;
        if self.read(&root, &name)?.as_ref() != Some(record) {
            return Err(io::Error::other(
                "thread scratch changed during closure check",
            ));
        }
        let leaf = Self::verified_leaf(&root, record)?;
        let leaf_name = record.leaf_name();
        Ok(move || {
            let _lock = lock;
            purge_scratch_contents(&leaf)?;
            unlinkat(&root, leaf_name.as_str(), AtFlags::REMOVEDIR)?;
            fs::remove_file(marker(&root, &name))?;
            fs::remove_file(directory_path(&root).join(format!("{name}.lock")))
        })
    }
}

impl Lease {
    #[cfg(test)]
    pub(crate) fn test_path(&self, storage: &Storage) -> PathBuf {
        storage.path.join(self.record.leaf_name())
    }

    // Install before the privilege drop. Keep the pinned descriptor alive
    // through fork and use only prebuilt arguments and syscalls in the child.
    pub(super) fn isolate(self: &std::sync::Arc<Self>, command: &mut tokio::process::Command) {
        let lease = self.clone();
        use rustix::mount::{MoveMountFlags, OpenTreeFlags, move_mount, open_tree};
        for key in ["TMPDIR", "TMP", "TEMP"] {
            command.env(key, "/tmp");
        }
        // SAFETY: no allocation, logging, or locking between fork and exec.
        unsafe {
            command.pre_exec(move || {
                // An inherited fd points into the parent's mount namespace.
                // Clone the pinned tree while it is still in our namespace.
                let tree = open_tree(
                    &lease.leaf,
                    c"",
                    OpenTreeFlags::OPEN_TREE_CLONE
                        | OpenTreeFlags::OPEN_TREE_CLOEXEC
                        | OpenTreeFlags::AT_EMPTY_PATH,
                )?;
                let null = std::ptr::null();
                if libc::unshare(libc::CLONE_NEWNS) != 0
                    || libc::mount(
                        null,
                        c"/".as_ptr(),
                        null,
                        libc::MS_PRIVATE | libc::MS_REC,
                        null.cast(),
                    ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                move_mount(
                    &tree,
                    c"",
                    rustix::fs::CWD,
                    c"/tmp",
                    MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH,
                )?;
                if libc::mount(null, c"/tmp".as_ptr(), null, libc::MS_PRIVATE, null.cast()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn fixture() -> (tempfile::TempDir, Storage, HostAccount) {
        let dir = tempfile::tempdir().unwrap();
        let meta = dir.path().metadata().unwrap();
        let storage = Storage {
            instance: Uuid::new_v4(),
            path: dir.path().join("scratch"),
            owner: meta.uid(),
        };
        let account = HostAccount {
            name: "agent".into(),
            uid: meta.uid(),
            gid: meta.gid(),
            home: dir.path().into(),
        };
        (dir, storage, account)
    }

    #[test]
    fn instance_identity_tracks_both_endpoints_and_ignores_credentials() {
        use crate::config::{ForgejoConfig, Forges};
        use crate::location::ForgeKind;
        let id = |api: &str, web: Option<&str>| {
            let forges = Forges {
                forgejo: Some(ForgejoConfig {
                    base_url: api.into(),
                    web_url: web.map(str::to_owned),
                    ..Default::default()
                }),
                ..Default::default()
            };
            instance(&forges, ForgeKind::Forgejo).unwrap()
        };
        let original = id("http://localhost:3000", Some("https://example.org/forge"));
        assert_eq!(
            original,
            id(
                "http://user:pass@localhost:3000/",
                Some("https://EXAMPLE.org:443/forge/")
            )
        );
        assert_ne!(
            original,
            id("http://localhost:3000", Some("https://example.org/other"))
        );
        assert_ne!(
            original,
            id("http://localhost:3001", Some("https://example.org/forge"))
        );
        assert_eq!(
            id("https://example.org", None),
            id("https://example.org/", Some("https://example.org"))
        );
    }

    #[test]
    fn interrupted_creation_and_removal_allow_a_fresh_lease_without_adopting_unknown_files() {
        let (_dir, storage, account) = fixture();
        let name = storage.name("one");
        let root = storage.root().unwrap();
        let path = marker(&root, &name);
        let unknown = storage.path.join(&name);
        fs::create_dir(&unknown).unwrap();
        fs::write(unknown.join("keep"), "original").unwrap();
        // Restart after creating an empty marker, before writing a record.
        File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let first = storage.acquire("one", &account).unwrap();
        let leaf = first.test_path(&storage);
        assert!(!leaf.join("keep").exists());
        drop(first);
        let snapshot = storage.records(None).unwrap().pop().unwrap();
        // Restart between the two unlinks in the purge.
        fs::remove_dir(&leaf).unwrap();
        let second = storage.acquire("one", &account).unwrap();
        assert_ne!(second.record.generation, snapshot.generation);
        assert!(second.test_path(&storage).is_dir());
        drop(second);
        assert!(storage.claim(&snapshot).is_err());
        assert_eq!(
            fs::read_to_string(unknown.join("keep")).unwrap(),
            "original"
        );
        // Never treat corrupt, non-empty metadata as an interrupted creation.
        fs::write(&path, b"unknown").unwrap();
        assert!(storage.acquire("one", &account).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"unknown");
    }

    #[test]
    fn live_leases_and_reopened_threads_survive_old_closure_checks() {
        let (dir, storage, account) = fixture();
        let first = storage.acquire("one", &account).unwrap();
        let path = storage.path.join(first.record.leaf_name());
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o700);
        let outside = dir.path().join("keep");
        fs::write(&outside, "keep").unwrap();
        fs::create_dir(path.join("nested")).unwrap();
        std::os::unix::fs::symlink(&outside, path.join("nested/link")).unwrap();
        let second = storage.acquire("one", &account).unwrap();
        assert_eq!(first.record.generation, second.record.generation);
        assert_ne!(first.record.revision, second.record.revision);
        drop(first);
        assert!(storage.records(None).unwrap().is_empty());
        drop(second);
        let closed = storage.records(Some("one")).unwrap().pop().unwrap();
        let active = storage.acquire("one", &account).unwrap();
        assert!(storage.claim(&closed).is_err());
        drop(active);
        drop(storage.acquire("two", &account).unwrap());
        assert!(storage.claim(&closed).is_err());
        let fresh = storage.records(Some("one")).unwrap().pop().unwrap();
        storage.claim(&fresh).unwrap()().unwrap();
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(outside).unwrap(), "keep");
        assert_eq!(storage.records(None).unwrap()[0].key, "two");
        drop(storage.acquire("one", &account).unwrap());
        assert!(storage.claim(&closed).is_err());
        assert_eq!(storage.records(Some("one")).unwrap().len(), 1);
    }

    #[test]
    fn mismatched_account_replaced_leaf_and_unsafe_marker_are_retained() {
        let (_dir, storage, mut account) = fixture();
        drop(storage.acquire("one", &account).unwrap());
        account.uid += 1;
        assert!(storage.acquire("one", &account).is_err());
        let record = storage.records(None).unwrap().pop().unwrap();
        let path = storage.path.join(record.leaf_name());
        fs::rename(&path, storage.path.join("saved")).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("keep"), "keep").unwrap();
        account.uid -= 1;
        assert!(storage.acquire("one", &account).is_err());
        assert!(storage.claim(&record).is_err());
        assert!(path.join("keep").is_file());
        fs::set_permissions(
            storage
                .path
                .join(storage.name("one"))
                .with_extension("json"),
            Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(storage.records(None).unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore = "requires private user and mount namespaces"]
    async fn child_mount_hides_parent_tmp_and_isolates_threads() {
        let (dir, storage, account) = fixture();
        let sentinel = dir.path().join("keep");
        fs::write(&sentinel, "gateway").unwrap();
        let run = |key: &str, script: &str| {
            let lease = Arc::new(storage.acquire(key, &account).unwrap());
            let mut command = tokio::process::Command::new("/bin/sh");
            command.args(["-ec", script]).env("SENTINEL", &sentinel);
            lease.isolate(&mut command);
            async move {
                assert!(command.status().await.unwrap().success());
            }
        };
        run(
            "one",
            r#"test ! -e "$SENTINEL"
            test "$TMPDIR:$TMP:$TEMP" = /tmp:/tmp:/tmp
            echo private > /tmp/probe
            sh -ec 'test "$(cat "$TMPDIR/probe")" = private'"#,
        )
        .await;
        run("two", "test ! -e /tmp/probe; echo different > /tmp/probe").await;
        run("one", r#"test "$(cat /tmp/probe)" = private"#).await;
        assert_eq!(fs::read_to_string(sentinel).unwrap(), "gateway");
        assert!(!std::path::Path::new("/tmp/probe").exists());
    }

    #[tokio::test]
    #[ignore = "requires private user and mount namespaces"]
    async fn pooled_pi_reuses_only_the_same_mount() {
        use crate::agent::session::SessionStore;
        use crate::agent::{
            Agent, AgentContext, AgentRequest, conversation_key, pi_rpc::PiPoolAgent,
        };
        use crate::config::PiRpcConfig;
        use crate::executor::Executor;
        let (dir, storage, account) = fixture();
        let config = PiRpcConfig {
            command: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_pi_rpc.py").into(),
            session_per_conversation: false,
            timeout_secs: 10,
            ..Default::default()
        };
        let pool = PiPoolAgent::new(&config, Arc::new(SessionStore::default()), 2);
        let mut ids = vec![];
        for n in [1, 2, 1] {
            let request = AgentRequest {
                location: format!("http://forge.local/o/r/issues/{n}")
                    .parse()
                    .unwrap(),
                message: "go".into(),
            };
            let lease = storage.acquire(&format!("issue-{n}"), &account).unwrap();
            let context = AgentContext {
                workspace: dir.path().to_owned(),
                repository: "o/r".into(),
                issue_number: Some(n),
                executor: Arc::new(Executor {
                    thread: Some(Arc::new(lease)),
                    ..Executor::direct()
                }),
                ..Default::default()
            };
            assert!(pool.run(&request, &context).await.unwrap().success);
            ids.push(
                pool.conversation_binding(&conversation_key(&context))
                    .unwrap(),
            );
        }
        assert_ne!(ids[0], ids[1]);
        assert_eq!(ids[0], ids[2]);
        assert_eq!(pool.live_agents(), 2);
        assert!(storage.records(None).unwrap().is_empty());
    }
}
