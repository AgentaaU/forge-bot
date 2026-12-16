//! Shared bare repositories and their linked checkout registrations.

use super::*;
use sha2::{Digest, Sha256};

const PREFIX: &str = ".forge-bot-repo-";
const PENDING: &str = "pending-worktree-";
const MARKER: &str = "forge-bot-managed";

pub(super) fn backing_name(forge: ForgeKind, user: Option<&str>, url: &str) -> String {
    let key = format!("{forge}\0{}\0{url}", user.unwrap_or_default());
    format!("{PREFIX}{}.git", hex::encode(Sha256::digest(key)))
}

// A concurrent fork can inherit the open file description until exec. Closing
// our descriptor alone would then leave the repository locked by that child.
pub(super) struct RepoLock(File);

impl Drop for RepoLock {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "failed to unlock workspace repository");
        }
    }
}

pub(super) async fn lock(repo: &Path) -> io::Result<RepoLock> {
    let dir = open_directory(repo)?;
    tokio::task::spawn_blocking(move || {
        dir.lock()?;
        Ok(RepoLock(dir))
    })
    .await?
}

pub(super) async fn initialize(executor: &Executor, host: Option<&str>, repo: &Path) -> Result<()> {
    if !repo.join("HEAD").try_exists()? {
        run_git(executor, host, repo, &["init", "--bare"]).await?;
    }
    // Fetch into tracking refs only. Local branches belong to the agents.
    run_git(
        executor,
        host,
        repo,
        &[
            "config",
            "--local",
            "--replace-all",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    )
    .await?;
    Ok(())
}

pub(super) async fn add(
    executor: &Executor,
    host: Option<&str>,
    repo: &Path,
    checkout: &Path,
    credentials: &[(String, String)],
) -> Result<()> {
    let absolute = fs::canonicalize(checkout)?;
    let path = absolute.to_string_lossy();
    let mut args = vec!["-c", "worktree.useRelativePaths=false", "worktree", "add"];
    let branch;
    let oid = fetch_checkout(executor, host, repo, credentials)
        .await
        .map_err(|error| BotError::Agent {
            name: "workspace".into(),
            reason: error.to_string(),
        })?;
    if let Some(commit) = &oid {
        args.extend(["--detach", &path, commit]);
    } else {
        // An empty remote has no commit to detach at.
        branch = format!("forge-bot/{}", Uuid::new_v4());
        args.extend(["--orphan", "-b", &branch, &path]);
    }
    run_git(executor, host, repo, &args).await?;
    let admin = check_backing(checkout, repo)?;
    // Only worktrees we create receive a marker. Git removes it along with
    // the registration if the user later replaces this checkout.
    executor.create_dir_all(&admin.join(MARKER), host).await
}

// The setup lock protects this private ref. An empty refmap prevents Git
// from also updating tracking refs via remote.origin.fetch.
async fn fetch_checkout(
    executor: &Executor,
    host: Option<&str>,
    repo: &Path,
    credentials: &[(String, String)],
) -> Result<Option<String>> {
    // Git can resolve a HEAD refspec to refs/tags/HEAD. Use the exact
    // advertised name and inspect all refs to distinguish an empty remote.
    let refs =
        run_git_with_credentials(executor, host, repo, &["ls-remote", "origin"], credentials)
            .await?;
    if refs.is_empty() {
        return Ok(None);
    }
    let head = refs
        .lines()
        .find_map(|line| line.strip_suffix("\tHEAD"))
        .ok_or_else(|| anyhow::anyhow!("nonempty remote does not advertise HEAD"))?;

    run_git_with_credentials(
        executor,
        host,
        repo,
        &[
            "fetch",
            "--no-auto-maintenance",
            "--no-tags",
            "--no-prune",
            "--no-write-fetch-head",
            "--refmap=",
            "origin",
            &format!("+{head}:refs/forge-bot/checkout"),
        ],
        credentials,
    )
    .await?;
    let oid = run_git(
        executor,
        host,
        repo,
        &["rev-parse", "--verify", "refs/forge-bot/checkout^{commit}"],
    )
    .await?;
    if oid.trim() != head {
        return Err(anyhow::anyhow!("checkout commit does not match advertised HEAD").into());
    }
    Ok(Some(head.to_owned()))
}

pub(super) fn check_backing(checkout: &Path, repo: &Path) -> io::Result<PathBuf> {
    let checkout = open_directory(checkout)?;
    let path = gitdir(&checkout)?;
    let link = Registration::inspect(&open_directory(repo)?, &path)?;
    if link.backlink != fs::read_link(directory_path(&checkout))?.join(".git") {
        return Err(io::Error::other(
            "worktree registration points to another checkout",
        ));
    }
    Ok(path)
}

fn gitdir(dir: &File) -> io::Result<PathBuf> {
    let contents = read_metadata(dir, ".git")?;
    contents
        .strip_prefix("gitdir: ")
        .map(|s| PathBuf::from(s.trim_end()))
        .ok_or_else(|| io::Error::other("invalid worktree gitdir"))
}

fn read_metadata(dir: &File, name: &str) -> io::Result<String> {
    use std::io::Read;
    let mut file = File::from(openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let mut text = String::new();
    if !file.metadata()?.is_file() || file.by_ref().take(8193).read_to_string(&mut text)? > 8192 {
        return Err(io::Error::other("invalid worktree metadata"));
    }
    Ok(text)
}

/// Hold the repository lock and both directory descriptors through retirement.
/// Never run Git as the gateway or follow a checkout's arbitrary gitdir path.
pub(super) struct Registration {
    // Only open() acquires its own lock. Setup and retries borrow theirs.
    _lock: Option<RepoLock>,
    parent: File,
    name: OsString,
    pub admin: File,
    backlink: PathBuf,
}

impl Registration {
    pub fn open(namespace: &File, checkout: &File) -> io::Result<Option<Self>> {
        let path = gitdir(checkout)?;
        let Some(repo) = Self::try_lock(namespace, &path)? else {
            return Ok(None);
        };
        let mut link = Self::inspect(&repo.0, &path)?;
        link._lock = Some(repo);
        if link.backlink != fs::read_link(directory_path(checkout))?.join(".git") {
            return Ok(None);
        }
        Ok(Some(link))
    }

    fn try_lock(namespace: &File, path: &Path) -> io::Result<Option<RepoLock>> {
        let Some(repo_name) = path
            .ancestors()
            .nth(2)
            .and_then(Path::file_name)
            .and_then(OsStr::to_str)
        else {
            return Ok(None);
        };
        if !repo_name
            .strip_prefix(PREFIX)
            .and_then(|s| s.strip_suffix(".git"))
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Ok(None);
        }
        let repo = open_child_directory(namespace, OsStr::new(repo_name))?;
        // Never delay job admission for a fetch in progress.
        match repo.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
        Ok(Some(RepoLock(repo)))
    }

    // Only open a direct child of the pinned repository's worktrees directory.
    fn inspect(repo: &File, path: &Path) -> io::Result<Self> {
        let parent = open_child_directory(repo, OsStr::new("worktrees"))?;
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("missing registration name"))?;
        let admin = open_child_directory(&parent, name)?;
        if fs::read_link(directory_path(&admin))? != path
            || read_metadata(&admin, "commondir")?.trim_end() != "../.."
        {
            return Err(io::Error::other("workspace belongs to another repository"));
        }
        let backlink = PathBuf::from(read_metadata(&admin, "gitdir")?.trim_end());
        Ok(Self {
            _lock: None,
            parent,
            name: name.to_owned(),
            admin,
            backlink,
        })
    }

    // The private trash name binds the verified checkout to this registration.
    // It is deliberately ineligible for purge until the second move succeeds.
    pub fn stage(
        &self,
        trash: &WorkspaceTrash,
        path: &Path,
        checkout: &File,
    ) -> io::Result<String> {
        let pending = self.pending_name(checkout)?;
        trash.retire_as(path, checkout, &pending)?;
        Ok(pending)
    }

    pub fn finish(&self, trash: &WorkspaceTrash, pending: &str) -> io::Result<()> {
        trash.retire_as(
            &directory_path(&self.parent).join(&self.name),
            &self.admin,
            &retired_admin(pending),
        )?;
        release(trash, pending)
    }

    fn pending_name(&self, checkout: &File) -> io::Result<String> {
        let mut hash = Sha256::new();
        for dir in [checkout, &self.admin] {
            let (dev, ino) = directory_identity(&dir.metadata()?);
            hash.update(dev.to_le_bytes());
            hash.update(ino.to_le_bytes());
        }
        hash.update(
            fs::read_link(directory_path(&self.admin))?
                .as_os_str()
                .as_encoded_bytes(),
        );
        hash.update([0]);
        hash.update(self.backlink.as_os_str().as_encoded_bytes());
        Ok(format!("{PENDING}{}", hex::encode(hash.finalize())))
    }

    pub fn removable(&self) -> io::Result<bool> {
        open_child_directory(&self.admin, OsStr::new(MARKER))?;
        match fs::symlink_metadata(directory_path(&self.admin).join("locked")) {
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // A linked checkout's own admin directory does not list its descendants.
        // Inspect the shared registrations, including locked and user-created ones.
        let checkout = self
            .backlink
            .parent()
            .ok_or_else(|| io::Error::other("invalid backlink"))?;
        for entry in fs::read_dir(directory_path(&self.parent))? {
            let name = entry?.file_name();
            if name == self.name {
                continue;
            }
            let other = open_child_directory(&self.parent, &name)?;
            // Git may write a relative gitdir for a user-created worktree. Resolve
            // it lexically without following an agent-supplied path as the gateway.
            let target = read_metadata(&other, "gitdir")?;
            let mut path = fs::read_link(directory_path(&other))?;
            for component in Path::new(target.trim_end()).components() {
                match component {
                    Component::ParentDir => {
                        path.pop();
                    }
                    _ => path.push(component),
                }
            }
            if path.starts_with(checkout) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

// A deterministic destination lets a restart distinguish a completed second
// move from an unverified or temporarily missing registration.
fn retired_admin(pending: &str) -> String {
    format!(
        "{VERIFIED_PREFIX}{}",
        Uuid::new_v5(&Uuid::NAMESPACE_OID, pending.as_bytes())
    )
}

fn release(trash: &WorkspaceTrash, pending: &str) -> io::Result<()> {
    renameat_with(
        &trash.0,
        pending,
        &trash.0,
        format!("{VERIFIED_PREFIX}{}", Uuid::new_v4()).as_str(),
        RenameFlags::NOREPLACE,
    )?;
    Ok(())
}

/// Retry before a sweep, or before creating a new checkout under an already
/// held repository lock. Never prune the repository's other registrations.
pub(super) fn retry_pending(
    trash: &WorkspaceTrash,
    root: &File,
    target: Option<(&RepoLock, &Path)>,
    mounts: &[Mount],
) -> io::Result<()> {
    visit_directories(&trash.0, Path::new(TRASH_DIR), |name, _, _| {
        if !name.starts_with(PENDING) {
            return Ok(());
        }
        // Both moves are verified in private trash. Release the checkout before
        // purge removes the matching admin directory, even if the repo is busy.
        if open_child_directory(&trash.0, OsStr::new(&retired_admin(name))).is_ok() {
            return release(trash, name);
        }
        let checkout = open_child_directory(&trash.0, OsStr::new(name))?;
        let path = gitdir(&checkout)?;
        let Some(backing) = path.ancestors().nth(2) else {
            return Ok(());
        };
        let acquired;
        let repo = if let Some((locked, _)) = target {
            if fs::read_link(directory_path(&locked.0))? != backing {
                return Ok(());
            }
            locked
        } else {
            // Bound all lookups to the cleanup root or one user namespace.
            let Some(namespace) = backing.parent() else {
                return Ok(());
            };
            let root_path = fs::read_link(directory_path(root))?;
            let namespace = if namespace == root_path {
                root.try_clone()?
            } else if namespace.parent() == Some(&root_path)
                && let Some(user) = namespace.file_name().and_then(OsStr::to_str)
                && is_valid_user_identifier(user)
            {
                open_child_directory(root, OsStr::new(user))?
            } else {
                return Ok(());
            };
            let Some(repo) = Registration::try_lock(&namespace, &path)? else {
                return Ok(());
            };
            acquired = repo;
            &acquired
        };
        let link = Registration::inspect(&repo.0, &path)?;
        if link.pending_name(&checkout)? != name
            || !link.removable()?
            || has_mount_at_or_below(&link.admin, mounts)?
            || has_registered_worktrees(&link.admin)?
        {
            return Ok(());
        }
        if let Some((_, dir)) = target
            && fs::canonicalize(dir)?.join(".git") != link.backlink
        {
            return Ok(());
        }
        // Never detach metadata from a replacement checkout.
        match fs::symlink_metadata(&link.backlink) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => link.finish(trash, name),
            _ => Ok(()),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dropping_owner_unlocks_even_with_an_inherited_descriptor() {
        let temp = tempfile::tempdir().unwrap();
        let root = open_directory(temp.path()).unwrap();
        let repo = temp
            .path()
            .join(backing_name(ForgeKind::Forgejo, None, "repo"));
        fs::create_dir(&repo).unwrap();
        let path = repo.join("worktrees/issue");
        let probe = open_directory(&repo).unwrap();
        let check = |owner: RepoLock| {
            // dup and fork both keep the same open file description alive.
            let inherited = owner.0.try_clone().unwrap();
            assert!(matches!(
                probe.try_lock(),
                Err(fs::TryLockError::WouldBlock)
            ));
            drop(owner);
            probe.try_lock().unwrap();
            probe.unlock().unwrap();
            drop(inherited);
        };
        check(lock(&repo).await.unwrap());
        check(Registration::try_lock(&root, &path).unwrap().unwrap());
    }
}
