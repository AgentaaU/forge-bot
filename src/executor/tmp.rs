//! Independent retention for tools that bypass the executor's private TMPDIR.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rustix::fs::{Dir, Mode, OFlags, openat};

use super::{Executor, parse_passwd, scratch};
use crate::config::{Config, expand_tilde};
use crate::identity::Identities;
use crate::workspace::{
    bind_path_within_root, bind_sources_within_root, checkout_path_within_root, directory_path,
    mount_id, open_directory,
};

mod stage;
use stage::Stage;

// Bound stack and descriptor use even for adversarially deep trees.
const MAX_DEPTH: usize = 128;

pub(crate) fn sweep(
    config: &Config,
    executor: &Executor,
    identities: &Identities,
) -> io::Result<()> {
    let policy = Policy::resolve(config, executor, identities)?;
    policy.run(
        Path::new("/tmp"),
        0,
        Path::new("/proc"),
        SystemTime::now(),
        config.executor.tmp_retention_secs,
    )?;
    Ok(())
}

#[derive(Default)]
struct Policy {
    groups: HashMap<u32, PathBuf>,
    protected: Vec<PathBuf>,
}

impl Policy {
    fn resolve(config: &Config, executor: &Executor, identities: &Identities) -> io::Result<Self> {
        // The service can outlive a passwd change. Require an unambiguous
        // match to the account the executor actually uses.
        let current = parse_passwd(&fs::read_to_string(expand_tilde(
            &config.executor.passwd_file,
        ))?);
        let mut policy = Self {
            protected: vec![
                expand_tilde(&config.workspace.root),
                expand_tilde(&config.session.dir),
            ],
            ..Self::default()
        };
        let mut excluded = HashSet::new();
        for user in identities
            .users()
            .iter()
            .filter(|user| !user.host_user.is_empty())
        {
            let account = executor
                .account(&user.host_user)
                .ok_or_else(|| io::Error::other("unresolved host account"))?;
            policy.protected.push(account.home.clone());
            let mut matches = current
                .iter()
                .filter(|a| a.uid == account.uid || a.name == account.name);
            if !user.is_agent()
                || account.uid == 0
                || !account.home.is_absolute()
                || matches.next() != Some(account)
                || matches.next().is_some()
            {
                excluded.insert(account.uid);
                continue;
            }
            policy
                .groups
                .insert(account.uid, executor.cgroup_root.join(&account.name));
        }
        policy.groups.retain(|uid, _| !excluded.contains(uid));
        Ok(policy)
    }

    fn run(
        &self,
        path: &Path,
        owner: u32,
        proc: &Path,
        now: SystemTime,
        secs: u64,
    ) -> io::Result<usize> {
        if secs == 0 {
            return Ok(0);
        }
        let cutoff = now
            .checked_sub(Duration::from_secs(secs))
            .ok_or_else(|| io::Error::other("invalid /tmp retention"))?;
        let root = open_directory(path)?;
        let meta = root.metadata()?;
        if meta.uid() != owner || meta.mode() & libc::S_ISVTX == 0 {
            return Err(io::Error::other("unsafe shared temporary root"));
        }
        let protected = self.protected_names(&root)?;
        // Defer accounts running other software outside our cgroups as well.
        let busy = active_uids(proc)?;
        let mount = mount_id(&root)?;
        let mut candidates = HashMap::new();
        for (&uid, group) in &self.groups {
            if !busy.contains(&uid) {
                match idle(group) {
                    Ok(true) => {
                        candidates.insert(
                            uid,
                            Candidate {
                                uid,
                                group,
                                cutoff,
                                proc,
                                mount,
                            },
                        );
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, uid, "skipping account with unknown activity")
                    }
                }
            }
        }
        let mut removed = 0;
        let mut failed = 0;
        let mut staging: Option<Stage<'_>> = None;
        let mut consider = |name: &OsStr| -> io::Result<bool> {
            if protected.contains(name)
                || staging
                    .as_ref()
                    .is_some_and(|stage| name == stage.name.as_str())
            {
                return Ok(false);
            }
            if let Some(name) = Stage::stage_name(name) {
                Stage::open(&root, name, owner)
                    .and_then(|stage| stage.recover(&candidates))
                    .map_err(|error| io::Error::other(format!("cannot recover {name}: {error}")))?;
                return Ok(false);
            }
            if candidates.is_empty() {
                return Ok(false);
            }
            let entry = pin(&root, name, mount)?;
            let Some(check) = candidates.get(&entry.metadata()?.uid()) else {
                return Ok(false);
            };
            if !check.stale_tree(&entry, 0, false)? || !check.idle()? {
                return Ok(false);
            }
            let stage = match &staging {
                Some(dir) => dir,
                None => staging.insert(Stage::create(&root, owner)?),
            };
            stage.remove(&root, name, &entry, check, 0)?;
            Ok(true)
        };
        for entry in fs::read_dir(directory_path(&root))? {
            match entry.and_then(|e| consider(&e.file_name())) {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(error) => {
                    failed += 1;
                    tracing::warn!(%error, "skipping shared /tmp entry");
                }
            }
        }
        tracing::info!(removed, failed, "finished shared /tmp cleanup");
        Ok(removed)
    }

    // Protect entire top-level containers, including paths reached via
    // symlinks and configured roots whose final components don't exist yet.
    fn protected_names(&self, root: &File) -> io::Result<HashSet<OsString>> {
        let scratch = Path::new(scratch::ROOT).file_name().unwrap();
        let mut names = HashSet::from([scratch.to_owned()]);
        let root_path = fs::read_link(directory_path(root))?;
        let mut managed = vec![root_path.join(scratch), PathBuf::from(scratch::FALLBACK)];
        for protected in &self.protected {
            let absolute = std::path::absolute(protected)?;
            for ancestor in absolute.ancestors() {
                let resolved = match ancestor.canonicalize() {
                    Ok(resolved) => open_directory(&resolved)?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                let missing = absolute.strip_prefix(ancestor).unwrap();
                if missing.as_os_str().is_empty()
                    && checkout_path_within_root(&resolved, root)?.is_some()
                {
                    return Err(io::Error::other("temporary root under managed storage"));
                }
                let visible = fs::read_link(directory_path(&resolved))?;
                managed.push(visible.join(missing));
                let backing = bind_path_within_root(root, &resolved)?;
                for relative in visible
                    .strip_prefix(&root_path)
                    .ok()
                    .into_iter()
                    .chain(backing.as_deref())
                {
                    let target = relative.join(missing);
                    let Some(name) = target.iter().next() else {
                        return Err(io::Error::other("temporary root is managed storage"));
                    };
                    names.insert(name.to_owned());
                }
                break;
            }
        }
        for source in bind_sources_within_root(root, &managed)? {
            if let Some(name) = source.iter().next() {
                names.insert(name.to_owned());
            }
        }
        Ok(names)
    }
}

// An account cgroup covers all run subgroups, including Git helpers and
// pooled Pi processes between requests. Unknown state is never idle.
pub(crate) fn idle(group: &Path) -> io::Result<bool> {
    let events = fs::read_to_string(group.join("cgroup.events"))?;
    let mut states = events
        .lines()
        .filter_map(|line| line.strip_prefix("populated "));
    match (states.next(), states.next()) {
        (Some("0"), None) => Ok(true),
        (Some("1"), None) => Ok(false),
        _ => Err(io::Error::other("uncertain account cgroup state")),
    }
}

fn active_uids(proc: &Path) -> io::Result<HashSet<u32>> {
    let mut busy = HashSet::new();
    for entry in fs::read_dir(proc)? {
        let entry = entry?;
        if !entry.file_name().as_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let status = match fs::read(entry.path().join("status")) {
            Ok(status) => status,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !entry.path().try_exists()? => {
                continue;
            }
            Err(e) => return Err(e),
        };
        // Process names need not be UTF-8.
        let status = String::from_utf8_lossy(&status);
        let mut ids = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .ok_or_else(|| io::Error::other("missing process UIDs"))?
            .split_whitespace();
        for _ in 0..4 {
            busy.insert(
                ids.next()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| io::Error::other("invalid process UIDs"))?,
            );
        }
    }
    Ok(busy)
}

// O_PATH pins even a FIFO or symlink without opening its target or blocking.
fn pin(parent: &File, name: &OsStr, mount: u64) -> io::Result<File> {
    let entry = File::from(openat(
        parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if mount_id(&entry)? != mount {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    }
    Ok(entry)
}

fn children(dir: &File, mut visit: impl FnMut(&OsStr) -> io::Result<bool>) -> io::Result<bool> {
    // Never refresh the access time of a tree we're checking for expiry.
    let fd = openat(
        dir,
        ".",
        OFlags::DIRECTORY | OFlags::NOATIME | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    for entry in Dir::new(fd)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." && !visit(OsStr::from_bytes(name))? {
            return Ok(false);
        }
    }
    Ok(true)
}

struct Candidate<'a> {
    proc: &'a Path,
    group: &'a Path,
    uid: u32,
    mount: u64,
    cutoff: SystemTime,
}

impl Candidate<'_> {
    fn idle(&self) -> io::Result<bool> {
        Ok(!active_uids(self.proc)?.contains(&self.uid) && idle(self.group)?)
    }

    fn stale(&self, meta: &Metadata, moved: bool) -> io::Result<bool> {
        // rename updates ctime on the moved inode only.
        let changed = SystemTime::UNIX_EPOCH
            .checked_add(Duration::new(meta.ctime() as u64, meta.ctime_nsec() as u32));
        Ok(meta.uid() == self.uid
            && (meta.is_dir() || (meta.is_file() && meta.nlink() == 1))
            && meta.modified()? <= self.cutoff
            && meta.accessed()? <= self.cutoff
            && (moved || changed.is_some_and(|time| time <= self.cutoff)))
    }

    fn stale_tree(&self, entry: &File, depth: usize, moved: bool) -> io::Result<bool> {
        let meta = entry.metadata()?;
        if depth > MAX_DEPTH || !self.stale(&meta, moved)? {
            return Ok(false);
        }
        if !meta.is_dir() {
            return Ok(true);
        }
        children(entry, |name| {
            self.stale_tree(&pin(entry, name, self.mount)?, depth + 1, false)
        })
    }
}

#[cfg(test)]
mod tests;
