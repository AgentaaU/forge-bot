//! A private, locked directory per sweep. Every move gets a separate
//! directory so the original (possibly non-UTF-8) name survives a crash.
//! Renaming that directory publishes verification atomically. Descendants
//! are staged separately too, so a partial purge can resume at any level.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;

use rustix::fs::{AtFlags, Mode, RenameFlags, mkdirat, renameat_with, unlinkat};
use uuid::Uuid;

use super::{Candidate, MAX_DEPTH, children, idle, pin};
use crate::workspace::{directory_identity, directory_path, mount_id, open_child_directory};

const PREFIX: &str = ".forge-bot-tmp-";

pub(super) struct Stage<'a> {
    root: &'a File,
    pub(super) name: String,
    dir: File,
    owner: u32,
}

fn private_dir(parent: &File, name: &OsStr, owner: u32) -> io::Result<File> {
    let dir = open_child_directory(parent, name)?;
    let meta = dir.metadata()?;
    if meta.uid() != owner || meta.mode() & 0o7777 != 0o700 {
        return Err(io::Error::other("unsafe /tmp staging directory"));
    }
    Ok(dir)
}

impl<'a> Stage<'a> {
    pub(super) fn stage_name(name: &OsStr) -> Option<&str> {
        let name = name.to_str()?;
        Uuid::parse_str(name.strip_prefix(PREFIX)?).ok()?;
        Some(name)
    }

    pub(super) fn create(root: &'a File, owner: u32) -> io::Result<Self> {
        let name = format!("{PREFIX}{}", Uuid::new_v4());
        mkdirat(root, name.as_str(), Mode::RWXU)?;
        Self::open(root, &name, owner)
    }

    pub(super) fn open(root: &'a File, name: &str, owner: u32) -> io::Result<Self> {
        let dir = private_dir(root, name.as_ref(), owner)?;
        dir.try_lock()?;
        Ok(Self {
            root,
            name: name.into(),
            dir,
            owner,
        })
    }

    #[cfg(test)]
    pub(super) fn inherited_descriptor(&self) -> File {
        self.dir.try_clone().unwrap()
    }

    pub(super) fn remove(
        &self,
        parent: &File,
        name: &OsStr,
        entry: &File,
        check: &Candidate<'_>,
        depth: usize,
    ) -> io::Result<()> {
        let mut slot = self.begin(parent, name, entry, check, depth)?;
        if let Err(error) = self.verify(&mut slot, name, entry, check, depth) {
            match renameat_with(&slot.dir, name, parent, name, RenameFlags::NOREPLACE) {
                Ok(()) => self.discard_empty(&slot.id),
                Err(restore) => tracing::warn!(
                    %restore, stage = self.name, slot = slot.id, ?name,
                    "preserved unverified /tmp entry after restore failed"
                ),
            }
            return Err(error);
        }
        // Once published, keep any remaining work private for the next sweep.
        self.purge(&slot, name, entry, check, depth)
    }

    pub(super) fn begin(
        &self,
        parent: &File,
        name: &OsStr,
        entry: &File,
        check: &Candidate<'_>,
        depth: usize,
    ) -> io::Result<Slot> {
        let before = entry.metadata()?;
        if depth > MAX_DEPTH || !check.stale(&before, false)? {
            return Err(io::Error::other("temporary entry changed"));
        }
        let id = format!(
            "pending-{}-{}-{}-{}",
            parent.metadata()?.ino(),
            before.uid(),
            before.dev(),
            before.ino()
        );
        mkdirat(&self.dir, id.as_str(), Mode::RWXU)?;
        let dir = private_dir(&self.dir, id.as_ref(), self.owner)?;
        renameat_with(parent, name, &dir, name, RenameFlags::NOREPLACE)
            .inspect_err(|_| self.discard_empty(&id))?;
        Ok(Slot { id, dir })
    }

    pub(super) fn verify(
        &self,
        pending: &mut Slot,
        name: &OsStr,
        entry: &File,
        check: &Candidate<'_>,
        depth: usize,
    ) -> io::Result<()> {
        let staged = pin(&pending.dir, name, check.mount)?;
        let meta = staged.metadata()?;
        if directory_identity(&meta) != directory_identity(&entry.metadata()?)
            || !check.stale(&meta, true)?
        {
            return Err(io::Error::other("temporary entry replaced"));
        }
        // Recheck all processes after scanning the whole tree. Nested
        // moves also check for executor jobs starting during a long purge.
        let ready = if depth == 0 {
            check.stale_tree(&staged, 0, true)? && check.idle()?
        } else {
            idle(check.group)?
        };
        if !ready {
            return Err(io::Error::other("temporary tree or account became active"));
        }
        let id = pending.id.replacen("pending-", "verified-", 1);
        renameat_with(
            &self.dir,
            pending.id.as_str(),
            &self.dir,
            id.as_str(),
            RenameFlags::NOREPLACE,
        )?;
        pending.id = id;
        Ok(())
    }

    fn purge(
        &self,
        slot: &Slot,
        name: &OsStr,
        entry: &File,
        check: &Candidate<'_>,
        depth: usize,
    ) -> io::Result<()> {
        let flags = if entry.metadata()?.is_dir() {
            children(entry, |child| {
                let item = pin(entry, child, check.mount)?;
                self.remove(entry, child, &item, check, depth + 1)?;
                Ok(true)
            })?;
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        unlinkat(&slot.dir, name, flags)?;
        self.discard_empty(&slot.id);
        Ok(())
    }

    fn discard_empty(&self, id: &str) {
        if let Err(error) = unlinkat(&self.dir, id, AtFlags::REMOVEDIR) {
            tracing::warn!(%error, stage = self.name, id, "could not discard empty staging directory");
        }
    }

    pub(super) fn recover(&self, candidates: &HashMap<u32, Candidate<'_>>) -> io::Result<()> {
        for item in fs::read_dir(directory_path(&self.dir))? {
            let slot = item?.file_name();
            if let Err(error) = self.retry(&slot, candidates) {
                tracing::warn!(%error, stage = self.name, ?slot, "retained interrupted /tmp cleanup for recovery");
            }
        }
        Ok(())
    }

    fn retry(&self, id: &OsStr, candidates: &HashMap<u32, Candidate<'_>>) -> io::Result<()> {
        let id = id
            .to_str()
            .ok_or_else(|| io::Error::other("unknown staging name"))?;
        let Some((state @ ("pending" | "verified"), rest)) = id.split_once('-') else {
            return Err(io::Error::other("unknown staging name"));
        };
        let Some((parent, identity)) = rest.split_once('-') else {
            return Err(io::Error::other("invalid staging name"));
        };
        if parent.parse::<u64>().is_err()
            || identity.split('-').count() != 3
            || identity.split('-').any(|part| part.parse::<u64>().is_err())
        {
            return Err(io::Error::other("invalid staging identity"));
        }
        let dir = private_dir(&self.dir, id.as_ref(), self.owner)?;
        let mut contents = fs::read_dir(directory_path(&dir))?;
        let Some(item) = contents.next() else {
            // Interrupted before the move or after the last unlink.
            self.discard_empty(id);
            return Ok(());
        };
        let name = item?.file_name();
        if state != "verified" || contents.next().is_some() {
            return Err(io::Error::other(
                "unverified move requires manual inspection",
            ));
        }
        let entry = pin(&dir, &name, mount_id(&self.dir)?)?;
        let meta = entry.metadata()?;
        if identity != format!("{}-{}-{}", meta.uid(), meta.dev(), meta.ino()) {
            return Err(io::Error::other("staged identity changed"));
        }
        let check = candidates
            .get(&meta.uid())
            .ok_or_else(|| io::Error::other("owner no longer eligible or idle"))?;
        // Moving children out changes the verified directory's mtime and
        // ctime. Its access time and all remaining descendants must still
        // pass retention. A staged file only had its ctime changed.
        let stale = if meta.is_dir() {
            meta.accessed()? <= check.cutoff
                && children(&entry, |child| {
                    check.stale_tree(&pin(&entry, child, check.mount)?, 1, false)
                })?
        } else {
            check.stale(&meta, true)?
        };
        if !stale || !check.idle()? {
            return Err(io::Error::other("staged tree or owner active"));
        }
        self.purge(&Slot { id: id.into(), dir }, &name, &entry, check, 0)?;
        tracing::info!(stage = self.name, id, "finished interrupted /tmp cleanup");
        Ok(())
    }
}

pub(super) struct Slot {
    pub(super) id: String,
    dir: File,
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if let Err(error) = unlinkat(self.root, self.name.as_str(), AtFlags::REMOVEDIR) {
            tracing::warn!(%error, stage = self.name, "could not remove /tmp staging directory");
        }
        // A child forked by another worker can retain the open file description
        // until exec. Release the sweep lock even if the stage still has work.
        if let Err(error) = self.dir.unlock() {
            tracing::warn!(%error, stage = self.name, "could not unlock /tmp staging directory");
        }
    }
}
