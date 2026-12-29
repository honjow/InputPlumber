//! Crash-recoverable replacement of a permission-hidden character node.
//!
//! Never unlink the public pathname. The original is moved to a private
//! backup using RENAME_NOREPLACE, and a pre-created, journaled replacement
//! is published with link(2), which fails if anything has occupied the name.
//! This emits MOVED_FROM + CREATE in the public directory, and DELETE_SELF
//! on the old inode only if it is later discarded on true unplug. The
//! original inode remains available so unhide restores devtmpfs ownership. It does not revoke
//! an already open file descriptor; clients must observe the events.
use super::{
    is_recordable_type, path_absent, read_hidden_record, record_hidden_node, restored_node_path,
    trusted_directory, uevent_device_name_matches, valid_node_name, validate_record_directory,
    NodeAttributes, SAVED_PERMISSIONS,
};
use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    ffi::CString,
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{chown, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
};

pub(super) const RECREATE_DIR: &str = "/dev/inputplumber/recreate";
const JOURNAL: &str = "journal.json";
const PREPARED: &str = "prepared";
const BACKUP: &str = "backup";
const RETIRED: &str = "retired";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    dev: u64,
    ino: u64,
    rdev: u64,
}
impl Identity {
    fn from(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            rdev: meta.rdev(),
        }
    }
    fn matches(self, meta: &fs::Metadata) -> bool {
        self == Self::from(meta)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Intent,
    Prepared,
    Moved,
    Linked,
    Committed,
    Restoring,
    Retiring,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Journal {
    version: u8,
    old: NodeAttributes,
    new: Option<NodeAttributes>,
    registration: Identity,
    phase: Phase,
}
impl Journal {
    fn valid(&self) -> bool {
        self.version == 1
            && self.old.mode != 0
            && self.old.mode <= 0o7777
            && match self.new {
                None => self.phase == Phase::Intent,
                Some(new) => {
                    self.phase != Phase::Intent
                        && new.device == self.old.device
                        && new.rdev == self.old.rdev
                        && new.inode != self.old.inode
                        && new.mode == self.old.mode
                        && new.uid == self.old.uid
                        && new.gid == self.old.gid
                }
            }
    }
}

/// Implementations differ only in how a node and its kernel registration are
/// obtained. Tests use ordinary files in a scratch directory, never /dev.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegistrationState {
    Current,
    Changed,
    Missing,
}

trait Backend {
    fn usable_node(&self, metadata: &fs::Metadata) -> bool;
    fn prepare_node(&self, path: &Path, rdev: u64) -> io::Result<()>;
    fn registration_state(&self, journal: &Journal) -> io::Result<RegistrationState>;
    fn registration_matches(&self, journal: &Journal) -> io::Result<bool> {
        Ok(self.registration_state(journal)? == RegistrationState::Current)
    }
    fn current_attrs(&self) -> Option<NodeAttributes>;
    fn commit_attrs(&self, old: NodeAttributes, new: NodeAttributes) -> io::Result<()>;
    fn invalidate_attrs(&self, old: NodeAttributes, new: Option<NodeAttributes>) -> io::Result<()>;
    // The foreign backup in a race is never deleted. Restoring it, without
    // overwriting any destination, is safe only while its registered name is valid.
    fn can_return_foreign(&self, metadata: &fs::Metadata) -> bool;
    fn restore_attrs(
        &self,
        path: &Path,
        attrs: NodeAttributes,
        journal: &Journal,
    ) -> io::Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Recovery {
    None,
    Recreated,
    Stale,
}

struct Transaction {
    dir: PathBuf,
    canonical: PathBuf,
}
impl Transaction {
    fn new(dir: PathBuf, canonical: PathBuf) -> Self {
        Self { dir, canonical }
    }
    fn journal_path(&self) -> PathBuf {
        self.dir.join(JOURNAL)
    }
    fn prepared(&self) -> PathBuf {
        self.dir.join(PREPARED)
    }
    fn backup(&self) -> PathBuf {
        self.dir.join(BACKUP)
    }
    fn retired(&self) -> PathBuf {
        self.dir.join(RETIRED)
    }

    fn read_journal(&self) -> io::Result<Journal> {
        if !private_dir(&self.dir)? {
            return Err(other("untrusted transaction directory"));
        }
        let path = self.journal_path();
        let expected = fs::symlink_metadata(&path)?;
        if !expected.is_file() {
            return Err(other("transaction journal is not a regular file"));
        }
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let actual = file.metadata()?;
        if !actual.is_file()
            || actual.uid() != unsafe { libc::geteuid() }
            || actual.permissions().mode() & 0o077 != 0
            || !Identity::from(&expected).matches(&actual)
        {
            return Err(other("untrusted transaction journal"));
        }
        // A journal is small and has only fixed fields.
        let mut bytes = Vec::new();
        Read::by_ref(&mut file).take(4097).read_to_end(&mut bytes)?;
        if bytes.len() > 4096 {
            return Err(other("oversized transaction journal"));
        }
        let journal: Journal = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if !journal.valid() {
            return Err(other("inconsistent transaction journal"));
        }
        Ok(journal)
    }

    fn write_journal(&self, journal: Journal) -> io::Result<()> {
        if !journal.valid() || !private_dir(&self.dir)? {
            return Err(other("invalid transaction journal or directory"));
        }
        // Fixed, private temp name is safe to unlink if left by a crash:
        // it is never a device, never used as authority, and never published.
        let temp = self.dir.join("journal.tmp");
        match fs::symlink_metadata(&temp) {
            Ok(meta) if meta.is_file() && meta.uid() == unsafe { libc::geteuid() } => {
                fs::remove_file(&temp)?
            }
            Ok(_) => return Err(other("unexpected transaction temp path")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let data = serde_json::to_vec(&journal).map_err(io::Error::other)?;
        file.write_all(&data)?;
        file.sync_all()?;
        fs::rename(&temp, self.journal_path())?;
        File::open(&self.dir)?.sync_all()
    }

    fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
        match fs::symlink_metadata(path) {
            Ok(meta) => Ok(Some(meta)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn matches(path: &Path, attrs: NodeAttributes, backend: &impl Backend) -> io::Result<bool> {
        Ok(Self::metadata(path)?
            .is_some_and(|meta| backend.usable_node(&meta) && attrs.matches(&meta)))
    }

    fn remove_known(path: &Path, attrs: NodeAttributes, backend: &impl Backend) -> io::Result<()> {
        if path_absent(path)? {
            return Ok(());
        }
        if !Self::matches(path, attrs, backend)? {
            return Err(other("refusing to delete unexpected private node"));
        }
        // Both names are in a private, root-owned transaction directory; no
        // public device pathname is ever removed by this operation.
        fs::remove_file(path)
    }

    fn clean_private(&self, journal: Journal, backend: &impl Backend) -> io::Result<()> {
        if let Some(new) = journal.new {
            Self::remove_known(&self.prepared(), new, backend)?;
        } else if let Some(meta) = Self::metadata(&self.prepared())? {
            // Crash after mknod but before the prepared identity was recorded.
            // It cannot have been published: no backup was allowed in Intent.
            // Require the exclusively-created private node, same device kind,
            // mode and number, and one link before removing this orphan.
            if journal.phase != Phase::Intent
                || !path_absent(&self.backup())?
                || !backend.usable_node(&meta)
                || meta.rdev() != journal.old.rdev
                || meta.dev() != journal.old.device
                || meta.ino() == journal.old.inode
                || meta.permissions().mode() & 0o7777 != 0
                || meta.nlink() != 1
            {
                return Err(other("unverified orphan replacement"));
            }
            fs::remove_file(self.prepared())?;
        }
        Self::remove_known(&self.backup(), journal.old, backend)?;
        if let Some(new) = journal.new {
            Self::remove_known(&self.retired(), new, backend)?;
        } else if !path_absent(&self.retired())? {
            return Err(other("unverified retired node"));
        }
        Ok(())
    }

    fn remove_directory(&self) -> io::Result<()> {
        // Do not delete unexpected data with remove_dir_all.
        let temp = self.dir.join("journal.tmp");
        if let Some(meta) = Self::metadata(&temp)? {
            if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } {
                return Err(other("untrusted journal temporary"));
            }
            fs::remove_file(temp)?;
        }
        if !path_absent(&self.prepared())?
            || !path_absent(&self.backup())?
            || !path_absent(&self.retired())?
        {
            return Err(other("private node still requires recovery"));
        }
        for entry in fs::read_dir(&self.dir)? {
            if entry?.file_name() != JOURNAL {
                return Err(other("unexpected transaction directory entry"));
            }
        }
        if !path_absent(&self.journal_path())? {
            fs::remove_file(self.journal_path())?;
        }
        fs::remove_dir(&self.dir)
    }

    /// Recover incomplete transactions by observed inode locations, not merely
    /// phase: every filesystem action can succeed immediately before a crash.
    fn recover(&self, backend: &impl Backend) -> io::Result<Recovery> {
        if path_absent(&self.dir)? {
            return Ok(Recovery::None);
        }
        if !private_dir(&self.dir)? {
            return Err(other("untrusted transaction directory"));
        }
        if path_absent(&self.journal_path())? {
            // A crash before the Intent write may leave the private directory
            // and a partial journal temp, but cannot have moved a node.
            self.remove_directory()?;
            return Ok(Recovery::None);
        }
        let mut journal = self.read_journal()?;
        if journal.phase == Phase::Retiring {
            return self.recover_retiring(journal, backend);
        }
        if journal.phase == Phase::Restoring {
            return self.recover_restoring(journal, backend);
        }
        if !path_absent(&self.retired())? {
            return Err(other("retired node without retirement journal"));
        }
        let public = Self::metadata(&self.canonical)?;
        let backup = Self::metadata(&self.backup())?;
        let old_public = public
            .as_ref()
            .is_some_and(|m| backend.usable_node(m) && journal.old.matches(m));
        let old_backup = backup
            .as_ref()
            .is_some_and(|m| backend.usable_node(m) && journal.old.matches(m));
        let new_public = journal.new.is_some_and(|new| {
            public
                .as_ref()
                .is_some_and(|m| backend.usable_node(m) && new.matches(m))
        });
        if backup.is_some() && !old_backup {
            // The public name was replaced concurrently before our rename.
            // The unexpected backup is never deleted or chmodded. If still
            // registered and the name is free, return it without overwrite.
            if public.is_none()
                && backup
                    .as_ref()
                    .is_some_and(|m| backend.can_return_foreign(m))
            {
                rename_noreplace(&self.backup(), &self.canonical)?;
                self.clean_private(journal, backend)?;
                self.remove_directory()?;
                return Ok(Recovery::None);
            }
            return Err(other(
                "foreign node in private backup; preserve transaction for recovery",
            ));
        }
        match backend.registration_state(&journal)? {
            RegistrationState::Missing => {
                // Both the dev_t registration and sysfs class name are absent.
                // A manually-created node is not owned by devtmpfs and may
                // otherwise block later enumeration. Retire ONLY our synthetic
                // inode using a private no-overwrite move, not a public unlink.
                if new_public {
                    journal.phase = Phase::Retiring;
                    self.write_journal(journal)?;
                    return self.recover_retiring(journal, backend);
                }
                return self.invalidate_and_finish(journal, backend);
            }
            RegistrationState::Changed => {
                // A new registration already exists. Do not delete its public
                // node (even if the old synthetic inode is still there).
                if new_public {
                    return Err(other(
                        "stale synthetic public inode still requires retirement",
                    ));
                }
                return self.invalidate_and_finish(journal, backend);
            }
            RegistrationState::Current => (),
        }
        if new_public {
            let Some(new) = journal.new else {
                return Err(other("missing replacement identity"));
            };
            if journal.phase == Phase::Intent || !old_backup {
                return Err(other(
                    "replacement appeared without verified original backup",
                ));
            }
            if journal.phase != Phase::Committed {
                backend.commit_attrs(journal.old, new)?;
                journal.phase = Phase::Committed;
                self.write_journal(journal)?;
            } else if backend.current_attrs() != Some(new) {
                return Err(other(
                    "committed transaction has conflicting recovery attributes",
                ));
            }
            // Retain the original kernel-owned inode until unhide or proven
            // unplug. Only retire the extra private link to the synthetic.
            Self::remove_known(&self.prepared(), new, backend)?;
            return Ok(Recovery::Recreated);
        }
        if public.is_none() && old_backup {
            if journal.phase == Phase::Committed {
                return Err(other("committed synthetic node missing from known paths"));
            }
            // Failed publication or interrupted move: return the old inode.
            rename_noreplace(&self.backup(), &self.canonical)?;
            if !Self::matches(&self.canonical, journal.old, backend)? {
                return Err(other("returned original identity changed"));
            }
        } else if old_public && old_backup {
            return Err(other("original node is unexpectedly present twice"));
        } else if public.is_some() && old_backup {
            return Err(other(
                "foreign public node while original backup still needs recovery",
            ));
        } else if !old_public {
            // A different public inode is already present, or the device
            // vanished with no backup. Never overwrite or change its attrs.
            return self.invalidate_and_finish(journal, backend);
        }
        self.clean_private(journal, backend)?;
        self.remove_directory()?;
        Ok(Recovery::None)
    }

    fn invalidate_and_finish(
        &self,
        journal: Journal,
        backend: &impl Backend,
    ) -> io::Result<Recovery> {
        backend.invalidate_attrs(journal.old, journal.new)?;
        self.clean_private(journal, backend)?;
        self.remove_directory()?;
        Ok(Recovery::Stale)
    }

    /// The registration must be positively absent before moving an exact
    /// synthetic public inode out of the way. If a registration appears before
    /// or during the move, never overwrite it; return our known inode only if
    /// there is no canonical path and its dev_t is still registered for this name.
    fn recover_retiring(
        &self,
        mut journal: Journal,
        backend: &impl Backend,
    ) -> io::Result<Recovery> {
        let new = journal
            .new
            .ok_or_else(|| other("retirement has no synthetic identity"))?;
        let retired = self.retired();
        let public = Self::metadata(&self.canonical)?;
        let private = Self::metadata(&retired)?;
        let new_public = public
            .as_ref()
            .is_some_and(|m| backend.usable_node(m) && new.matches(m));
        let new_private = private
            .as_ref()
            .is_some_and(|m| backend.usable_node(m) && new.matches(m));
        if private.is_some() && !new_private {
            // A foreign entry was raced into the source before rename. Keep it
            // intact; return without overwrite if it is the current device.
            if public.is_none()
                && private
                    .as_ref()
                    .is_some_and(|m| backend.can_return_foreign(m))
            {
                rename_noreplace(&retired, &self.canonical)?;
                return self.invalidate_and_finish(journal, backend);
            }
            return Err(other("foreign retired node requires recovery"));
        }
        if new_public && new_private {
            return Err(other("synthetic node unexpectedly present twice"));
        }
        let state = backend.registration_state(&journal)?;
        if new_public && state == RegistrationState::Missing {
            // Recheck immediately before moving; no pathname unlink or overwrite.
            if backend.registration_state(&journal)? != RegistrationState::Missing
                || !Self::matches(&self.canonical, new, backend)?
            {
                return Err(other("registration or node appeared before retirement"));
            }
            rename_noreplace(&self.canonical, &retired)?;
            if !Self::matches(&retired, new, backend)? {
                return Err(other(
                    "foreign node moved during retirement; preserve journal",
                ));
            }
            // Recover based on the new observations, including a registration
            // that reappeared during the move.
            return self.recover_retiring(journal, backend);
        }
        if new_public && state == RegistrationState::Current {
            // Retirement was never needed: resume normal committed/linked
            // recovery without discarding the original recovery attributes.
            journal.phase = if backend.current_attrs() == Some(new) {
                Phase::Committed
            } else {
                Phase::Linked
            };
            self.write_journal(journal)?;
            return self.recover(backend);
        }
        if new_public && state == RegistrationState::Changed {
            return Err(other(
                "stale synthetic inode still occupies registered public name",
            ));
        }
        if new_private && public.is_none() && state == RegistrationState::Current {
            let metadata = private.as_ref().unwrap();
            if backend.can_return_foreign(metadata) {
                rename_noreplace(&retired, &self.canonical)?;
                if !Self::matches(&self.canonical, new, backend)? {
                    return Err(other("retired return identity changed"));
                }
                journal.phase = if backend.current_attrs() == Some(new) {
                    Phase::Committed
                } else {
                    Phase::Linked
                };
                self.write_journal(journal)?;
                return self.recover(backend);
            }
        }
        // No public inode is ever removed here. Known private nodes may be
        // retired only after a positive missing/changed registration result.
        if state == RegistrationState::Current {
            return Err(other(
                "current registration has conflicting retirement paths",
            ));
        }
        self.invalidate_and_finish(journal, backend)
    }

    /// The opt-in move path can also hold a known synthetic inode when the
    /// hardware disappears. Retire only that inode; the public path is untouched.
    fn retire_committed_moved(&self, moved: &Path, backend: &impl Backend) -> io::Result<Recovery> {
        let Some(parent) = moved.parent() else {
            return Err(other("invalid moved path"));
        };
        if !trusted_directory(parent)? {
            return Err(other("untrusted moved directory"));
        }
        let mut journal = self.read_journal()?;
        let new = journal
            .new
            .ok_or_else(|| other("no moved replacement identity"))?;
        if !matches!(journal.phase, Phase::Committed | Phase::Retiring)
            || !Self::matches(moved, new, backend)?
            || backend.registration_state(&journal)? == RegistrationState::Current
        {
            return Err(other(
                "refusing to retire unverified or still-registered moved node",
            ));
        }
        journal.phase = Phase::Retiring;
        self.write_journal(journal)?;
        rename_noreplace(moved, &self.retired())?;
        self.recover_retiring(journal, backend)
    }

    /// A live configuration change can move a previously recreated node
    /// into the opt-in sources directory. Recognize only the exact committed
    /// replacement and keep its registration-bound record until unhide.
    fn recover_committed_moved(&self, moved: &Path, backend: &impl Backend) -> io::Result<bool> {
        if path_absent(moved)? {
            return Ok(false);
        }
        let Some(parent) = moved.parent() else {
            return Err(other("invalid moved path"));
        };
        if !trusted_directory(parent)? {
            return Err(other("untrusted moved directory"));
        }
        let journal = self.read_journal()?;
        let Some(new) = journal.new else {
            return Err(other("no committed moved identity"));
        };
        if journal.phase != Phase::Committed
            || backend.current_attrs() != Some(new)
            || !Self::matches(&self.backup(), journal.old, backend)?
            || !backend.registration_matches(&journal)?
            || !path_absent(&self.canonical)?
            || !Self::matches(moved, new, backend)?
        {
            return Err(other(
                "unverified moved replacement or occupied canonical path",
            ));
        }
        Ok(true)
    }

    fn return_committed_moved(&self, moved: &Path, backend: &impl Backend) -> io::Result<()> {
        if !self.recover_committed_moved(moved, backend)? {
            return Ok(());
        }
        rename_noreplace(moved, &self.canonical)?;
        let journal = self.read_journal()?;
        let new = journal
            .new
            .ok_or_else(|| other("missing moved replacement identity"))?;
        if !Self::matches(&self.canonical, new, backend)?
            || !backend.registration_matches(&journal)?
        {
            return Err(other("returned replacement identity changed"));
        }
        Ok(())
    }

    /// Called only after the caller has removed the hide rules. Returning
    /// the original inode keeps devtmpfs ownership after the daemon stops.
    fn restore_committed(&self, backend: &impl Backend) -> io::Result<()> {
        let mut journal = self.read_journal()?;
        let new = journal
            .new
            .ok_or_else(|| other("no published replacement"))?;
        if journal.phase != Phase::Committed
            || backend.current_attrs() != Some(new)
            || !backend.registration_matches(&journal)?
            || !Self::matches(&self.canonical, new, backend)?
            || !Self::matches(&self.backup(), journal.old, backend)?
        {
            return Err(other(
                "replacement identity or recovery record changed before unhide",
            ));
        }
        journal.phase = Phase::Restoring;
        self.write_journal(journal)?;
        match self.recover_restoring(journal, backend)? {
            Recovery::None => Ok(()),
            Recovery::Stale | Recovery::Recreated => {
                Err(other("registration changed during restoration"))
            }
        }
    }

    fn recover_restoring(
        &self,
        mut journal: Journal,
        backend: &impl Backend,
    ) -> io::Result<Recovery> {
        let new = journal
            .new
            .ok_or_else(|| other("missing restoring identity"))?;
        let public = Self::metadata(&self.canonical)?;
        let old_backup = Self::matches(&self.backup(), journal.old, backend)?;
        let old_public = Self::matches(&self.canonical, journal.old, backend)?;
        let new_public = Self::matches(&self.canonical, new, backend)?;
        let new_retired = Self::matches(&self.retired(), new, backend)?;
        if (!old_backup && !path_absent(&self.backup())?)
            || (!new_retired && !path_absent(&self.retired())?)
            || (old_backup && old_public)
            || (new_public && new_retired)
        {
            return Err(other("conflicting inode in reverse recreation transaction"));
        }
        let state = backend.registration_state(&journal)?;
        if state != RegistrationState::Current {
            // Do not grant original attrs to an inode belonging to a changed
            // registration. Retire only our exact synthetic, on proven absence.
            if new_public {
                if state == RegistrationState::Changed {
                    return Err(other(
                        "stale synthetic inode still occupies registered public name",
                    ));
                }
                journal.phase = Phase::Retiring;
                self.write_journal(journal)?;
                return self.recover_retiring(journal, backend);
            }
            if old_public && state == RegistrationState::Changed {
                return Err(other("returned original has a changed registration"));
            }
            if old_public && state == RegistrationState::Missing {
                if backend.registration_state(&journal)? != RegistrationState::Missing
                    || !Self::matches(&self.canonical, journal.old, backend)?
                    || !path_absent(&self.backup())?
                {
                    return Err(other("original registration changed before retirement"));
                }
                rename_noreplace(&self.canonical, &self.backup())?;
                if !Self::matches(&self.backup(), journal.old, backend)? {
                    return Err(other("foreign original raced into retirement"));
                }
                if backend.registration_state(&journal)? == RegistrationState::Current {
                    return self.recover_restoring(journal, backend);
                }
            }
            return self.invalidate_and_finish(journal, backend);
        }
        let attrs = backend.current_attrs();
        if attrs.is_some_and(|a| a != new && a != journal.old) {
            return Err(other("conflicting attrs during reverse recreation"));
        }
        if new_public {
            if !old_backup
                || attrs != Some(new)
                || !backend.registration_matches(&journal)?
                || !Self::matches(&self.canonical, new, backend)?
            {
                return Err(other("cannot verify original backup before reverse move"));
            }
            rename_noreplace(&self.canonical, &self.retired())?;
            if !Self::matches(&self.retired(), new, backend)? {
                return Err(other("foreign inode raced into reverse move"));
            }
            return self.recover_restoring(journal, backend);
        }
        if public.is_none() {
            if !old_backup || !new_retired || !backend.registration_matches(&journal)? {
                return Err(other(
                    "missing verified original or replacement during reverse move",
                ));
            }
            rename_noreplace(&self.backup(), &self.canonical)?;
            if !Self::matches(&self.canonical, journal.old, backend)? {
                return Err(other("returned original identity changed"));
            }
            return self.recover_restoring(journal, backend);
        }
        if !old_public {
            return Err(other(
                "foreign public node prevents restoring original inode",
            ));
        }
        // Crash after invalidation or synthetic private cleanup: journal and
        // exact returned original inode still authorize idempotent restoration.
        if attrs.is_some() {
            backend.commit_attrs(new, journal.old)?;
        }
        backend.restore_attrs(&self.canonical, journal.old, &journal)?;
        backend.invalidate_attrs(journal.old, journal.new)?;
        self.clean_private(journal, backend)?;
        self.remove_directory()?;
        Ok(Recovery::None)
    }

    fn run(
        &self,
        old: NodeAttributes,
        registration: Identity,
        backend: &impl Backend,
    ) -> io::Result<Recovery> {
        if !Self::matches(&self.canonical, old, backend)?
            || Self::metadata(&self.canonical)?.is_none_or(|m| m.permissions().mode() & 0o7777 != 0)
        {
            return Err(other("original hidden node identity or mode changed"));
        }
        create_private_dir(&self.dir)?;
        let mut journal = Journal {
            version: 1,
            old,
            new: None,
            registration,
            phase: Phase::Intent,
        };
        self.write_journal(journal)?;
        backend.prepare_node(&self.prepared(), old.rdev)?;
        let prepared = fs::symlink_metadata(self.prepared())?;
        if !backend.usable_node(&prepared)
            || prepared.dev() != old.device
            || prepared.rdev() != old.rdev
            || prepared.ino() == old.inode
            || prepared.permissions().mode() & 0o7777 != 0
            || prepared.nlink() != 1
        {
            return Err(other(
                "prepared replacement is not a distinct hidden node on the same filesystem",
            ));
        }
        journal.new = Some(NodeAttributes {
            device: prepared.dev(),
            inode: prepared.ino(),
            rdev: prepared.rdev(),
            ..old
        });
        journal.phase = Phase::Prepared;
        self.write_journal(journal)?;
        if !backend.registration_matches(&journal)?
            || !Self::matches(&self.canonical, old, backend)?
        {
            return Err(other(
                "device disappeared or changed before moving its node",
            ));
        }
        rename_noreplace(&self.canonical, &self.backup())?;
        if !Self::matches(&self.backup(), old, backend)? {
            return Err(other("public name was concurrently replaced before move"));
        }
        journal.phase = Phase::Moved;
        self.write_journal(journal)?;
        if !backend.registration_matches(&journal)?
            || !Self::matches(&self.prepared(), journal.new.unwrap(), backend)?
        {
            return Err(other("device or prepared node changed before publication"));
        }
        // link() creates a new directory entry and fails with EEXIST without
        // overwriting a concurrent devtmpfs node. No public unlink is used.
        fs::hard_link(self.prepared(), &self.canonical)?;
        if !Self::matches(&self.canonical, journal.new.unwrap(), backend)? {
            return Err(other("published identity changed"));
        }
        journal.phase = Phase::Linked;
        self.write_journal(journal)?;
        self.recover(backend)
    }
}

/// Apply saved attributes through a held inode, not a reusable pathname.
/// Re-check kernel registration before and after. In the unavoidable window
/// between a kernel hotplug and the chmod, undo to the previous hidden owner
/// and mode 000 on this same held inode; never touch any foreign pathname.
fn restore_checked(
    path: &Path,
    attrs: NodeAttributes,
    require_char: bool,
    still_registered: impl Fn() -> io::Result<bool>,
) -> io::Result<()> {
    let handle = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let previous = handle.metadata()?;
    if previous.file_type().is_symlink()
        || (require_char && !is_recordable_type(&previous))
        || !attrs.matches(&previous)
        || !still_registered()?
    {
        return Err(other("held replacement identity or registration changed"));
    }
    let held = format!("/proc/self/fd/{}", handle.as_raw_fd());
    let valid_current = || -> io::Result<bool> {
        Ok(fs::symlink_metadata(path).is_ok_and(|m| attrs.matches(&m)) && still_registered()?)
    };
    if !valid_current()? {
        return Err(other("replacement path changed before unhide"));
    }
    let apply = (|| -> io::Result<()> {
        if previous.uid() != attrs.uid || previous.gid() != attrs.gid {
            chown(&held, Some(attrs.uid), Some(attrs.gid))?;
        }
        // Recheck after ownership change while permissions are still hidden.
        if !valid_current()? {
            return Err(other("registration changed during unhide"));
        }
        fs::set_permissions(&held, fs::Permissions::from_mode(attrs.mode))?;
        if !valid_current()? {
            return Err(other("registration changed during unhide"));
        }
        Ok(())
    })();
    if let Err(error) = apply {
        // Best effort fail-closed rollback, always against the held inode.
        if let Err(rollback) = fs::set_permissions(&held, fs::Permissions::from_mode(0o0)) {
            log::warn!("Cannot put replacement back into hidden mode: {rollback}");
        }
        if previous.uid() != attrs.uid || previous.gid() != attrs.gid {
            if let Err(rollback) = chown(&held, Some(previous.uid()), Some(previous.gid())) {
                log::warn!("Cannot restore replacement's hidden ownership: {rollback}");
            }
        }
        return Err(error);
    }
    Ok(())
}

fn other(message: &str) -> io::Error {
    io::Error::other(message)
}
fn private_dir(path: &Path) -> io::Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    Ok(trusted_directory(path)? && meta.permissions().mode() & 0o077 == 0)
}
fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    if !private_dir(path)? {
        return Err(other("untrusted private directory"));
    }
    Ok(())
}
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    if path_absent(path)? {
        create_private_dir(path)?;
    }
    if !private_dir(path)? {
        return Err(other("untrusted private directory"));
    }
    Ok(())
}
fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    let src = CString::new(src.as_os_str().as_bytes())?;
    let dst = CString::new(dst.as_os_str().as_bytes())?;
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            src.as_ptr(),
            libc::AT_FDCWD,
            dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Hold the sysfs directory corresponding to the current registered dev_t.
fn registration(name: &str, rdev: u64) -> io::Result<(File, Identity)> {
    let path = format!("/sys/dev/char/{}:{}", libc::major(rdev), libc::minor(rdev));
    // Follow the sysfs dev_t symlink to the actual device directory. The
    // handle pins that directory identity for the duration of a transaction.
    let handle = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(&path)?;
    let id = Identity::from(&handle.metadata()?);
    let held = format!("/proc/self/fd/{}/uevent", handle.as_raw_fd());
    let contents = fs::read_to_string(held)?;
    if !uevent_device_name_matches(name, &contents) || !id.matches(&fs::metadata(path)?) {
        return Err(other("sysfs registration does not match the device name"));
    }
    Ok((handle, id))
}

struct Production<'a> {
    name: &'a str,
    canonical: &'a str,
}
impl Backend for Production<'_> {
    fn usable_node(&self, metadata: &fs::Metadata) -> bool {
        is_recordable_type(metadata)
    }
    fn prepare_node(&self, path: &Path, rdev: u64) -> io::Result<()> {
        let name = CString::new(path.as_os_str().as_bytes())?;
        let ret = unsafe { libc::mknod(name.as_ptr(), libc::S_IFCHR, rdev) };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    fn registration_state(&self, journal: &Journal) -> io::Result<RegistrationState> {
        match registration(self.name, journal.old.rdev) {
            Ok((_, id)) => Ok(if id == journal.registration {
                RegistrationState::Current
            } else {
                RegistrationState::Changed
            }),
            Err(error) => {
                let class = if self.name.starts_with("hidraw") {
                    "hidraw"
                } else {
                    "input"
                };
                let class_path = Path::new("/sys/class").join(class).join(self.name);
                let dev_t_path = PathBuf::from(format!(
                    "/sys/dev/char/{}:{}",
                    libc::major(journal.old.rdev),
                    libc::minor(journal.old.rdev)
                ));
                // Require a positively registered current name before declaring
                // changed dev_t, even if its canonical devnode has not appeared.
                if let Ok(dev) = fs::read_to_string(class_path.join("dev")) {
                    if let Some((major, minor)) = dev.trim().split_once(':') {
                        if let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>())
                        {
                            let current = libc::makedev(major, minor);
                            if current != journal.old.rdev
                                && registration(self.name, current).is_ok()
                            {
                                return Ok(RegistrationState::Changed);
                            }
                        }
                    }
                }
                // Ordinary failed read is not proof of unplug. Both dev_t and
                // class-name entries must be absent on a present sysfs mount.
                if fs::metadata("/sys/dev/char").is_ok_and(|m| m.is_dir())
                    && fs::metadata("/sys/class").is_ok_and(|m| m.is_dir())
                    && path_absent(&dev_t_path)?
                    && path_absent(&class_path)?
                {
                    return Ok(RegistrationState::Missing);
                }
                Err(error)
            }
        }
    }
    fn current_attrs(&self) -> Option<NodeAttributes> {
        read_hidden_record(self.name).map(|(_, attrs)| attrs)
    }
    fn commit_attrs(&self, old: NodeAttributes, new: NodeAttributes) -> io::Result<()> {
        match self.current_attrs() {
            Some(attrs) if attrs == old || attrs == new => (),
            _ => return Err(other("cannot update unknown recovery record")),
        }
        record_hidden_node(self.name, self.canonical, new)?;
        SAVED_PERMISSIONS
            .lock()
            .map_err(|_| other("saved permissions lock"))?
            .insert(self.canonical.to_owned(), new);
        Ok(())
    }
    fn invalidate_attrs(&self, old: NodeAttributes, new: Option<NodeAttributes>) -> io::Result<()> {
        // Only invalidate our exact stale record, never any newer record.
        if self
            .current_attrs()
            .is_some_and(|a| a == old || Some(a) == new)
        {
            fs::remove_file(super::hidden_record_path(self.name))?;
        }
        let mut saved = SAVED_PERMISSIONS
            .lock()
            .map_err(|_| other("saved permissions lock"))?;
        if saved
            .get(self.canonical)
            .is_some_and(|a| *a == old || Some(*a) == new)
        {
            saved.remove(self.canonical);
        }
        Ok(())
    }
    fn can_return_foreign(&self, metadata: &fs::Metadata) -> bool {
        is_recordable_type(metadata) && registration(self.name, metadata.rdev()).is_ok()
    }
    fn restore_attrs(
        &self,
        path: &Path,
        attrs: NodeAttributes,
        journal: &Journal,
    ) -> io::Result<()> {
        let (_registration_handle, identity) = registration(self.name, attrs.rdev)?;
        if identity != journal.registration {
            return Err(other("kernel registration changed"));
        }
        restore_checked(path, attrs, true, || self.registration_matches(journal))
    }
}

pub(super) fn pending(name: &str) -> bool {
    valid_node_name(name) && !matches!(path_absent(&Path::new(RECREATE_DIR).join(name)), Ok(true))
}
fn transaction(name: &str) -> io::Result<Transaction> {
    if !valid_node_name(name) {
        return Err(other("invalid recreation device name"));
    }
    Ok(Transaction::new(
        Path::new(RECREATE_DIR).join(name),
        PathBuf::from(restored_node_path(name)),
    ))
}
fn trusted_root() -> io::Result<()> {
    if !trusted_directory(Path::new("/dev/inputplumber"))? || !private_dir(Path::new(RECREATE_DIR))?
    {
        return Err(other("untrusted recreation root"));
    }
    Ok(())
}
pub(super) fn recover(name: &str) -> io::Result<Recovery> {
    if !pending(name) {
        return Ok(Recovery::None);
    }
    trusted_root()?;
    let canonical = restored_node_path(name);
    let tx = transaction(name)?;
    let backend = Production {
        name,
        canonical: &canonical,
    };
    let moved = Path::new(super::SOURCES_DIR).join(name);
    if !path_absent(&moved)? {
        let mut journal = tx.read_journal()?;
        if matches!(journal.phase, Phase::Committed | Phase::Retiring)
            && backend.registration_state(&journal)? != RegistrationState::Current
        {
            return tx.retire_committed_moved(&moved, &backend);
        }
        if journal.phase == Phase::Retiring {
            // A crash before moving the known source into retirement followed
            // by the same registration returning: cancel only proven identity.
            let new = journal
                .new
                .ok_or_else(|| other("missing moved replacement"))?;
            if backend.current_attrs() != Some(new)
                || !Transaction::matches(&moved, new, &backend)?
                || !path_absent(&tx.canonical)?
                || !path_absent(&tx.retired())?
            {
                return Err(other("cannot cancel moved retirement"));
            }
            journal.phase = Phase::Committed;
            tx.write_journal(journal)?;
        }
        if tx.recover_committed_moved(&moved, &backend)? {
            return Ok(Recovery::Recreated);
        }
    }
    tx.recover(&backend)
}
/// The manager calls this only for a real remove (syspath gone), but independently
/// verify both sysfs entries are absent before retiring a synthetic node.
pub(super) fn retire_removed(name: &str) -> io::Result<Recovery> {
    if !pending(name) {
        return Ok(Recovery::None);
    }
    trusted_root()?;
    let tx = transaction(name)?;
    let canonical = restored_node_path(name);
    let backend = Production {
        name,
        canonical: &canonical,
    };
    let journal = tx.read_journal()?;
    if backend.registration_state(&journal)? == RegistrationState::Missing {
        super::remove_hide_rules_checked(name)?;
        return recover(name);
    }
    Ok(Recovery::None)
}

/// After proving an old registration is stale, ask udev for the current
/// device defaults rather than reading mode 000 as original attributes.
pub(super) async fn refresh_stale(name: &str, subsystem: &str) -> Result<(), Box<dyn Error>> {
    let canonical = restored_node_path(name);
    let current = fs::symlink_metadata(&canonical)?;
    if !is_recordable_type(&current) {
        return Err(other("stale replacement is not a character node").into());
    }
    let old_identity = Identity::from(&current);
    let (_handle, reg) = registration(name, current.rdev())?;
    super::remove_hide_rules_checked(name)?;
    super::reload_rules().await?;
    if current.permissions().mode() & 0o7777 == 0 {
        let mut command = tokio::process::Command::new("udevadm");
        command.kill_on_drop(true).args([
            "trigger",
            "--action",
            "add",
            "--settle",
            "--subsystem-match",
            subsystem,
            "--sysname-match",
            name,
        ]);
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(10), command.output()).await??;
        if !result.status.success() {
            return Err(other("failed to refresh stale node permissions").into());
        }
    }
    let refreshed = fs::symlink_metadata(&canonical)?;
    if !is_recordable_type(&refreshed)
        || !old_identity.matches(&refreshed)
        || registration(name, refreshed.rdev())?.1 != reg
        || refreshed.permissions().mode() & 0o7777 == 0
    {
        return Err(other("new registration changed or remains hidden after udev refresh").into());
    }
    Ok(())
}
pub(super) fn replace(name: &str, old: NodeAttributes) -> Result<Recovery, Box<dyn Error>> {
    match recover(name)? {
        Recovery::Recreated => return Ok(Recovery::Recreated),
        Recovery::Stale => return Ok(Recovery::Stale),
        Recovery::None => (),
    }
    validate_record_directory(Path::new("/dev/inputplumber"))?;
    ensure_private_dir(Path::new(RECREATE_DIR))?;
    let canonical = restored_node_path(name);
    let backend = Production {
        name,
        canonical: &canonical,
    };
    if backend.current_attrs() != Some(old) {
        return Err(other("original recovery record changed").into());
    }
    let (_registration_handle, identity) = registration(name, old.rdev)?;
    let _old_handle = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&canonical)?;
    let old_meta = _old_handle.metadata()?;
    if !is_recordable_type(&old_meta) || !old.matches(&old_meta) {
        return Err(other("held original device identity does not match recovery record").into());
    }
    let tx = transaction(name)?;
    match tx.run(old, identity, &backend) {
        Ok(result) => Ok(result),
        Err(original) => {
            // Try safe rollback/commit immediately, but preserve ambiguous
            // backup or failed recovery state for the next run. No overwrite.
            match tx.recover(&backend) {
                Ok(Recovery::Recreated) => return Ok(Recovery::Recreated),
                Ok(Recovery::None | Recovery::Stale) => (),
                Err(error) => log::warn!("Recovery of {name} remains pending: {error}"),
            }
            Err(original.into())
        }
    }
}
pub(super) fn restore_committed(name: &str) -> io::Result<()> {
    trusted_root()?;
    let canonical = restored_node_path(name);
    let tx = transaction(name)?;
    let backend = Production {
        name,
        canonical: &canonical,
    };
    tx.return_committed_moved(&Path::new(super::SOURCES_DIR).join(name), &backend)?;
    tx.restore_committed(&backend)
}
pub(super) fn forget_restored(name: &str) -> io::Result<()> {
    if !pending(name) {
        return Ok(());
    }
    trusted_root()?;
    let tx = transaction(name)?;
    let journal = tx.read_journal()?;
    if !path_absent(Path::new(&super::hidden_record_path(name)))? {
        return Err(other("recovery attributes still exist after unhide"));
    }
    if journal.phase != Phase::Committed
        || !path_absent(&tx.backup())?
        || !path_absent(&tx.prepared())?
    {
        return Err(other("recreation transaction still needs recovery"));
    }
    tx.remove_directory()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT: AtomicU64 = AtomicU64::new(0);
    const REG: Identity = Identity {
        dev: 1,
        ino: 2,
        rdev: 0,
    };

    struct Mock {
        attrs: Cell<Option<NodeAttributes>>,
        registration: Cell<Option<bool>>,
        missing: Cell<bool>,
        fail_prepare: Cell<bool>,
        fail_commit: Cell<bool>,
        foreign_registered: Cell<bool>,
    }
    impl Backend for Mock {
        fn usable_node(&self, metadata: &fs::Metadata) -> bool {
            metadata.is_file()
        }
        fn prepare_node(&self, path: &Path, _rdev: u64) -> io::Result<()> {
            if self.fail_prepare.get() {
                return Err(other("injected mknod failure"));
            }
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o000)
                .open(path)?;
            file.write_all(b"new")?;
            Ok(())
        }
        fn registration_state(&self, _journal: &Journal) -> io::Result<RegistrationState> {
            if self.missing.get() {
                return Ok(RegistrationState::Missing);
            }
            self.registration
                .get()
                .map(|current| {
                    if current {
                        RegistrationState::Current
                    } else {
                        RegistrationState::Changed
                    }
                })
                .ok_or_else(|| other("injected unavailable registration"))
        }
        fn current_attrs(&self) -> Option<NodeAttributes> {
            self.attrs.get()
        }
        fn commit_attrs(&self, old: NodeAttributes, new: NodeAttributes) -> io::Result<()> {
            if self.fail_commit.get() {
                return Err(other("injected attrs write failure"));
            }
            if self.attrs.get() != Some(old) && self.attrs.get() != Some(new) {
                return Err(other("unexpected attrs record"));
            }
            self.attrs.set(Some(new));
            Ok(())
        }
        fn invalidate_attrs(
            &self,
            old: NodeAttributes,
            new: Option<NodeAttributes>,
        ) -> io::Result<()> {
            if self.attrs.get().is_some_and(|a| a == old || Some(a) == new) {
                self.attrs.set(None);
            }
            Ok(())
        }
        fn can_return_foreign(&self, metadata: &fs::Metadata) -> bool {
            metadata.is_file() && self.foreign_registered.get()
        }
        fn restore_attrs(
            &self,
            path: &Path,
            attrs: NodeAttributes,
            journal: &Journal,
        ) -> io::Result<()> {
            restore_checked(path, attrs, false, || self.registration_matches(journal))
        }
    }
    struct Fixture {
        root: PathBuf,
        tx: Transaction,
        old: NodeAttributes,
        backend: Mock,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "inputplumber-recreate-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let public = root.join("public");
            fs::create_dir(&public).unwrap();
            let canonical = public.join("event123");
            fs::write(&canonical, b"old").unwrap();
            fs::set_permissions(&canonical, fs::Permissions::from_mode(0o640)).unwrap();
            let old = NodeAttributes::from_metadata(&fs::metadata(&canonical).unwrap(), 0o640);
            let tx = Transaction::new(root.join("private"), canonical);
            let backend = Mock {
                attrs: Cell::new(Some(old)),
                registration: Cell::new(Some(true)),
                missing: Cell::new(false),
                fail_prepare: Cell::new(false),
                fail_commit: Cell::new(false),
                foreign_registered: Cell::new(true),
            };
            Self {
                root,
                tx,
                old,
                backend,
            }
        }
        fn hide(&self) {
            fs::set_permissions(&self.tx.canonical, fs::Permissions::from_mode(0o0)).unwrap();
        }
        fn intent(&self) -> Journal {
            self.hide();
            create_private_dir(&self.tx.dir).unwrap();
            let journal = Journal {
                version: 1,
                old: self.old,
                new: None,
                registration: REG,
                phase: Phase::Intent,
            };
            self.tx.write_journal(journal).unwrap();
            journal
        }
        fn prepared(&self) -> Journal {
            let mut journal = self.intent();
            self.backend
                .prepare_node(&self.tx.prepared(), self.old.rdev)
                .unwrap();
            let prepared = fs::metadata(self.tx.prepared()).unwrap();
            journal.new = Some(NodeAttributes {
                device: prepared.dev(),
                inode: prepared.ino(),
                rdev: prepared.rdev(),
                ..self.old
            });
            journal.phase = Phase::Prepared;
            self.tx.write_journal(journal).unwrap();
            journal
        }
        fn moved(&self, advance: bool) -> Journal {
            let mut journal = self.prepared();
            rename_noreplace(&self.tx.canonical, &self.tx.backup()).unwrap();
            if advance {
                journal.phase = Phase::Moved;
                self.tx.write_journal(journal).unwrap();
            }
            journal
        }
        fn linked(&self, advance: bool) -> Journal {
            let mut journal = self.moved(true);
            fs::hard_link(self.tx.prepared(), &self.tx.canonical).unwrap();
            if advance {
                journal.phase = Phase::Linked;
                self.tx.write_journal(journal).unwrap();
            }
            journal
        }
        fn foreign_at_public(&self) -> NodeAttributes {
            fs::write(&self.tx.canonical, b"foreign").unwrap();
            fs::set_permissions(&self.tx.canonical, fs::Permissions::from_mode(0o600)).unwrap();
            NodeAttributes::from_metadata(&fs::metadata(&self.tx.canonical).unwrap(), 0o600)
        }
        fn assert_old_public(&self) {
            assert!(self.old.matches(&fs::metadata(&self.tx.canonical).unwrap()));
            assert_eq!(self.backend.attrs.get(), Some(self.old));
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn successful_recreation_preserves_original_attributes_and_duplicate_identity() {
        let f = Fixture::new();
        f.hide();
        assert_eq!(
            f.tx.run(f.old, REG, &f.backend).unwrap(),
            Recovery::Recreated
        );
        let new = f.backend.attrs.get().unwrap();
        assert!(new.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert_ne!(new.inode, f.old.inode);
        assert_eq!(
            (new.mode, new.uid, new.gid),
            (f.old.mode, f.old.uid, f.old.gid)
        );
        assert_eq!(
            fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
            0
        );
        assert!(f.old.matches(&fs::metadata(f.tx.backup()).unwrap()));
        assert!(path_absent(&f.tx.prepared()).unwrap());
        assert_eq!(f.tx.read_journal().unwrap().phase, Phase::Committed);
        // Running recovery for a second hide does not generate a third inode.
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::Recreated);
        assert_eq!(f.backend.attrs.get(), Some(new));
        assert!(new.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        // Restore original devtmpfs inode, then remove synthetic.
        f.tx.restore_committed(&f.backend).unwrap();
        assert_eq!(
            fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
            f.old.mode
        );
        assert!(f.old.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert!(f.backend.attrs.get().is_none());
        // Completed unhide is idempotent.
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::None);
        assert!(path_absent(&f.tx.dir).unwrap());
        assert!(f.backend.attrs.get().is_none());
    }

    #[test]
    fn before_intent_partial_journal_never_moves_public_node() {
        let f = Fixture::new();
        create_private_dir(&f.tx.dir).unwrap();
        fs::write(f.tx.dir.join("journal.tmp"), b"{").unwrap();
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::None);
        assert!(path_absent(&f.tx.dir).unwrap());
        f.assert_old_public();
    }

    #[test]
    fn preparation_failure_and_intent_orphan_recover_without_public_mutation() {
        let f = Fixture::new();
        f.hide();
        f.backend.fail_prepare.set(true);
        assert!(f.tx.run(f.old, REG, &f.backend).is_err());
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::None);
        f.assert_old_public();
        assert!(path_absent(&f.tx.dir).unwrap());
        f.intent();
        f.backend.fail_prepare.set(false);
        f.backend
            .prepare_node(&f.tx.prepared(), f.old.rdev)
            .unwrap();
        // Crash after creating private node, before Prepared record.
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::None);
        f.assert_old_public();
        assert!(path_absent(&f.tx.dir).unwrap());
    }

    #[test]
    fn prepared_but_not_moved_rolls_back_and_discards_only_known_private_inode() {
        let f = Fixture::new();
        f.prepared();
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::None);
        f.assert_old_public();
        assert!(path_absent(&f.tx.dir).unwrap());
    }

    #[test]
    fn crash_after_move_before_or_after_stage_write_restores_old_inode() {
        for advance in [false, true] {
            let f = Fixture::new();
            f.moved(advance);
            assert!(path_absent(&f.tx.canonical).unwrap());
            assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::None);
            f.assert_old_public();
            assert!(path_absent(&f.tx.dir).unwrap());
        }
    }

    #[test]
    fn crash_after_link_before_or_after_stage_write_commits_known_new_identity() {
        for advance in [false, true] {
            let f = Fixture::new();
            let journal = f.linked(advance);
            assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::Recreated);
            assert_eq!(f.backend.attrs.get(), journal.new);
            assert!(journal
                .new
                .unwrap()
                .matches(&fs::metadata(&f.tx.canonical).unwrap()));
            assert!(f.old.matches(&fs::metadata(f.tx.backup()).unwrap()));
            assert!(path_absent(&f.tx.prepared()).unwrap());
        }
    }

    #[test]
    fn failed_attrs_commit_retains_both_nodes_and_retries() {
        let f = Fixture::new();
        let journal = f.linked(true);
        f.backend.fail_commit.set(true);
        assert!(f.tx.recover(&f.backend).is_err());
        assert!(f.old.matches(&fs::metadata(f.tx.backup()).unwrap()));
        assert!(journal
            .new
            .unwrap()
            .matches(&fs::metadata(f.tx.prepared()).unwrap()));
        assert_eq!(f.backend.attrs.get(), Some(f.old));
        f.backend.fail_commit.set(false);
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::Recreated);
        assert_eq!(f.backend.attrs.get(), journal.new);
    }

    #[test]
    fn crash_after_attrs_commit_before_phase_or_private_cleanup_is_idempotent() {
        for committed in [false, true] {
            let f = Fixture::new();
            let mut journal = f.linked(true);
            f.backend
                .commit_attrs(journal.old, journal.new.unwrap())
                .unwrap();
            if committed {
                journal.phase = Phase::Committed;
                f.tx.write_journal(journal).unwrap();
                fs::remove_file(f.tx.prepared()).unwrap();
            }
            assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::Recreated);
            assert_eq!(f.backend.attrs.get(), journal.new);
            assert!(f.old.matches(&fs::metadata(f.tx.backup()).unwrap()));
        }
    }

    #[test]
    fn late_foreign_canonical_cannot_be_overwritten_by_link_or_rollback() {
        let f = Fixture::new();
        f.moved(true);
        let foreign = f.foreign_at_public();
        let error = fs::hard_link(f.tx.prepared(), &f.tx.canonical).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(rename_noreplace(&f.tx.backup(), &f.tx.canonical).is_err());
        // Keep the known backup while this is still the same registration:
        // no old permissions are transferred to a foreign inode.
        assert!(f.tx.recover(&f.backend).is_err());
        assert!(f.old.matches(&fs::metadata(f.tx.backup()).unwrap()));
        assert!(foreign.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert_eq!(
            fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        // Once sysfs proves a new registration, retire our old record/private nodes.
        f.backend.registration.set(Some(false));
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::Stale);
        assert!(foreign.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert!(f.backend.attrs.get().is_none());
    }

    #[test]
    fn name_replaced_before_move_returns_foreign_without_permissions_or_publication() {
        let f = Fixture::new();
        f.prepared();
        fs::rename(&f.tx.canonical, f.root.join("original")).unwrap();
        let foreign = f.foreign_at_public();
        // Simulate the race after precheck but before RENAME_NOREPLACE.
        rename_noreplace(&f.tx.canonical, &f.tx.backup()).unwrap();
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::None);
        assert!(foreign.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert_eq!(
            fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        assert_eq!(f.backend.attrs.get(), Some(f.old)); // stale, never applied
        assert!(path_absent(&f.tx.dir).unwrap());
    }

    #[test]
    fn foreign_backup_and_third_public_node_remain_untouched() {
        let f = Fixture::new();
        f.prepared();
        fs::rename(&f.tx.canonical, f.root.join("original")).unwrap();
        let foreign = f.foreign_at_public();
        rename_noreplace(&f.tx.canonical, &f.tx.backup()).unwrap();
        let third = f.foreign_at_public();
        assert!(f.tx.recover(&f.backend).is_err());
        assert!(foreign.matches(&fs::metadata(f.tx.backup()).unwrap()));
        assert!(third.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert_eq!(f.backend.attrs.get(), Some(f.old));
    }

    #[test]
    fn unavailable_sysfs_registration_preserves_recovery_without_moving_or_granting() {
        let f = Fixture::new();
        f.moved(true);
        f.backend.registration.set(None);
        assert!(f.tx.recover(&f.backend).is_err());
        assert!(path_absent(&f.tx.canonical).unwrap());
        assert!(f.old.matches(&fs::metadata(f.tx.backup()).unwrap()));
        assert_eq!(f.backend.attrs.get(), Some(f.old));
        // A later recovery can safely return the original once registration is known.
        f.backend.registration.set(Some(true));
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::None);
        f.assert_old_public();
    }

    #[test]
    fn changed_sysfs_registration_never_commits_old_attributes_to_replacement() {
        let f = Fixture::new();
        let journal = f.linked(true);
        f.backend.registration.set(Some(false));
        assert!(f.tx.recover(&f.backend).is_err());
        assert_eq!(f.backend.attrs.get(), Some(f.old));
        assert!(f.tx.journal_path().exists());
        assert!(journal
            .new
            .unwrap()
            .matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert_eq!(
            fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
            0
        );
    }

    #[test]
    fn invalid_or_partial_active_journal_never_deletes_backup() {
        let f = Fixture::new();
        f.moved(true);
        fs::write(f.tx.journal_path(), b"{").unwrap();
        assert!(f.tx.recover(&f.backend).is_err());
        assert!(f.old.matches(&fs::metadata(f.tx.backup()).unwrap()));
        assert!(path_absent(&f.tx.canonical).unwrap());
    }

    #[test]
    fn inotify_observes_public_move_and_create_and_old_fd_remains_open() {
        let f = Fixture::new();
        let mut old_fd = File::open(&f.tx.canonical).unwrap();
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0);
        let inotify = unsafe { File::from_raw_fd(fd) };
        use std::os::fd::FromRawFd;
        let public = CString::new(f.tx.canonical.parent().unwrap().as_os_str().as_bytes()).unwrap();
        let old = CString::new(f.tx.canonical.as_os_str().as_bytes()).unwrap();
        let dir_wd = unsafe {
            libc::inotify_add_watch(
                fd,
                public.as_ptr(),
                libc::IN_MOVED_FROM | libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_TO,
            )
        };
        let old_wd = unsafe {
            libc::inotify_add_watch(
                fd,
                old.as_ptr(),
                libc::IN_MOVE_SELF | libc::IN_DELETE_SELF | libc::IN_ATTRIB,
            )
        };
        assert!(dir_wd >= 0 && old_wd >= 0);
        f.hide();
        assert_eq!(
            f.tx.run(f.old, REG, &f.backend).unwrap(),
            Recovery::Recreated
        );
        fn drain(fd: i32) -> Vec<(i32, u32, String)> {
            let mut output = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let len = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                if len <= 0 {
                    break;
                }
                let mut offset = 0;
                while offset + std::mem::size_of::<libc::inotify_event>() <= len as usize {
                    let event = unsafe {
                        std::ptr::read_unaligned(
                            buf[offset..].as_ptr().cast::<libc::inotify_event>(),
                        )
                    };
                    offset += std::mem::size_of::<libc::inotify_event>();
                    let end = offset + event.len as usize;
                    let name = String::from_utf8_lossy(&buf[offset..end])
                        .trim_end_matches('\0')
                        .to_string();
                    output.push((event.wd, event.mask, name));
                    offset = end;
                }
            }
            output
        }
        let before_close = drain(inotify.as_raw_fd());
        assert!(before_close.iter().any(|(wd, mask, name)| *wd == dir_wd
            && mask & libc::IN_MOVED_FROM != 0
            && name == "event123"));
        assert!(before_close.iter().any(|(wd, mask, name)| *wd == dir_wd
            && mask & libc::IN_CREATE != 0
            && name == "event123"));
        assert!(!before_close.iter().any(|(wd, mask, name)| *wd == dir_wd
            && mask & libc::IN_DELETE != 0
            && name == "event123"));
        assert!(before_close
            .iter()
            .any(|(wd, mask, _)| *wd == old_wd && mask & libc::IN_MOVE_SELF != 0));
        let mut bytes = Vec::new();
        old_fd.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"old"); // A node replacement does not revoke active fds.
        drop(old_fd);
        let after_close = drain(inotify.as_raw_fd());
        eprintln!("inotify with held old fd: {before_close:?}; after close: {after_close:?}");
        // Original is retained: no DELETE_SELF on hide.
        assert!(!before_close
            .iter()
            .chain(after_close.iter())
            .any(|(wd, mask, _)| *wd == old_wd && mask & libc::IN_DELETE_SELF != 0));
        f.tx.restore_committed(&f.backend).unwrap();
        assert!(f.old.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        let restored = drain(inotify.as_raw_fd());
        eprintln!("inotify after original restore: {restored:?}");
        assert!(restored.iter().any(|(wd, mask, name)| *wd == dir_wd
            && mask & libc::IN_MOVED_TO != 0
            && name == "event123"));
    }

    #[test]
    fn unhide_checked_rolls_back_hidden_mode_when_registration_changes_mid_restore() {
        let f = Fixture::new();
        f.hide();
        assert_eq!(
            f.tx.run(f.old, REG, &f.backend).unwrap(),
            Recovery::Recreated
        );
        let new = f.backend.attrs.get().unwrap();
        let call = Cell::new(0);
        let result = restore_checked(&f.tx.canonical, new, false, || {
            let n = call.get();
            call.set(n + 1);
            Ok(n < 3) // after mode update the registration no longer matches
        });
        assert!(result.is_err());
        assert_eq!(
            fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
            0
        );
        assert_eq!(f.backend.attrs.get(), Some(new));
        assert_eq!(f.tx.read_journal().unwrap().phase, Phase::Committed);
    }

    #[test]
    fn unhide_committed_rejects_changed_record_and_foreign_public_inode() {
        let f = Fixture::new();
        f.hide();
        f.tx.run(f.old, REG, &f.backend).unwrap();
        let new = f.backend.attrs.get().unwrap();
        f.backend.attrs.set(Some(f.old));
        assert!(f.tx.restore_committed(&f.backend).is_err());
        assert_eq!(
            fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
            0
        );
        f.backend.attrs.set(Some(new));
        fs::rename(&f.tx.canonical, f.root.join("retired")).unwrap();
        let foreign = f.foreign_at_public();
        assert!(f.tx.restore_committed(&f.backend).is_err());
        assert!(foreign.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert_eq!(
            fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
            0o600
        );
    }

    #[test]
    fn committed_replacement_can_be_moved_and_returned_with_original_attributes() {
        let f = Fixture::new();
        f.hide();
        f.tx.run(f.old, REG, &f.backend).unwrap();
        let moved_dir = f.root.join("sources");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&moved_dir)
            .unwrap();
        let moved = moved_dir.join("event123");
        rename_noreplace(&f.tx.canonical, &moved).unwrap();
        assert!(f.tx.recover_committed_moved(&moved, &f.backend).unwrap());
        f.tx.return_committed_moved(&moved, &f.backend).unwrap();
        f.tx.restore_committed(&f.backend).unwrap();
        assert!(f.old.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert_eq!(
            fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
            f.old.mode
        );
    }

    #[test]
    fn moved_committed_rejects_old_or_foreign_inode_occupied_target_and_stale_registration() {
        let f = Fixture::new();
        let old_link = f.root.join("old-link");
        fs::hard_link(&f.tx.canonical, &old_link).unwrap();
        f.hide();
        f.tx.run(f.old, REG, &f.backend).unwrap();
        let new = f.backend.attrs.get().unwrap();
        let moved_dir = f.root.join("sources");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&moved_dir)
            .unwrap();
        let moved = moved_dir.join("event123");
        let new_hold = f.root.join("new-hold");
        rename_noreplace(&f.tx.canonical, &new_hold).unwrap();
        rename_noreplace(&old_link, &moved).unwrap();
        assert!(f.tx.recover_committed_moved(&moved, &f.backend).is_err());
        assert!(f.old.matches(&fs::metadata(&moved).unwrap()));
        fs::remove_file(&moved).unwrap();
        fs::write(&moved, b"foreign").unwrap();
        assert!(f.tx.recover_committed_moved(&moved, &f.backend).is_err());
        fs::remove_file(&moved).unwrap();
        rename_noreplace(&new_hold, &moved).unwrap();
        let foreign = f.foreign_at_public();
        assert!(f.tx.return_committed_moved(&moved, &f.backend).is_err());
        assert!(new.matches(&fs::metadata(&moved).unwrap()));
        assert!(foreign.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        fs::remove_file(&f.tx.canonical).unwrap();
        f.backend.registration.set(Some(false));
        assert!(f.tx.return_committed_moved(&moved, &f.backend).is_err());
        assert!(new.matches(&fs::metadata(&moved).unwrap()));
        assert!(path_absent(&f.tx.canonical).unwrap());
    }

    #[test]
    fn positive_unplug_retires_exact_synthetic_public_inode_without_blocking_name() {
        let f = Fixture::new();
        f.hide();
        f.tx.run(f.old, REG, &f.backend).unwrap();
        // A transient registration read error must *not* remove the node.
        f.backend.registration.set(None);
        assert!(f.tx.recover(&f.backend).is_err());
        assert!(f.tx.canonical.exists());
        f.backend.missing.set(true);
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::Stale);
        assert!(path_absent(&f.tx.canonical).unwrap());
        assert!(path_absent(&f.tx.dir).unwrap());
        assert!(f.backend.attrs.get().is_none());
        // A subsequent kernel enumeration can occupy the name freely.
        let replacement = f.foreign_at_public();
        assert!(replacement.matches(&fs::metadata(&f.tx.canonical).unwrap()));
    }

    #[test]
    fn unplug_retirement_crash_before_and_after_move_recovers_without_public_unlink() {
        for moved in [false, true] {
            let f = Fixture::new();
            f.hide();
            f.tx.run(f.old, REG, &f.backend).unwrap();
            let mut journal = f.tx.read_journal().unwrap();
            journal.phase = Phase::Retiring;
            f.tx.write_journal(journal).unwrap();
            if moved {
                rename_noreplace(&f.tx.canonical, &f.tx.retired()).unwrap();
            }
            f.backend.missing.set(true);
            assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::Stale);
            assert!(path_absent(&f.tx.canonical).unwrap());
            assert!(path_absent(&f.tx.dir).unwrap());
        }
    }

    #[test]
    fn new_registration_during_retirement_does_not_delete_public_device() {
        let f = Fixture::new();
        f.hide();
        f.tx.run(f.old, REG, &f.backend).unwrap();
        let mut journal = f.tx.read_journal().unwrap();
        journal.phase = Phase::Retiring;
        f.tx.write_journal(journal).unwrap();
        rename_noreplace(&f.tx.canonical, &f.tx.retired()).unwrap();
        let foreign = f.foreign_at_public();
        f.backend.registration.set(Some(false));
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::Stale);
        assert!(foreign.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert_eq!(
            fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        assert!(f.backend.attrs.get().is_none());
    }

    #[test]
    fn retirement_race_preserves_unexpected_private_inode_when_new_public_exists() {
        let f = Fixture::new();
        f.hide();
        f.tx.run(f.old, REG, &f.backend).unwrap();
        let mut journal = f.tx.read_journal().unwrap();
        journal.phase = Phase::Retiring;
        f.tx.write_journal(journal).unwrap();
        fs::rename(&f.tx.canonical, f.root.join("synthetic")).unwrap();
        let foreign = f.foreign_at_public();
        rename_noreplace(&f.tx.canonical, &f.tx.retired()).unwrap();
        let third = f.foreign_at_public();
        assert!(f.tx.recover(&f.backend).is_err());
        assert!(foreign.matches(&fs::metadata(f.tx.retired()).unwrap()));
        assert!(third.matches(&fs::metadata(&f.tx.canonical).unwrap()));
    }

    #[test]
    fn known_moved_synthetic_is_retired_on_proven_unplug_without_touching_public() {
        let f = Fixture::new();
        f.hide();
        f.tx.run(f.old, REG, &f.backend).unwrap();
        let moved_dir = f.root.join("sources");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&moved_dir)
            .unwrap();
        let moved = moved_dir.join("event123");
        rename_noreplace(&f.tx.canonical, &moved).unwrap();
        assert!(f.tx.retire_committed_moved(&moved, &f.backend).is_err());
        f.backend.missing.set(true);
        assert_eq!(
            f.tx.retire_committed_moved(&moved, &f.backend).unwrap(),
            Recovery::Stale
        );
        assert!(path_absent(&moved).unwrap());
        assert!(path_absent(&f.tx.canonical).unwrap());
        assert!(f.backend.attrs.get().is_none());
    }
    #[test]
    fn reverse_recreation_recovers_each_crash_window_and_original_identity() {
        for stage in 0..=5 {
            let f = Fixture::new();
            f.hide();
            f.tx.run(f.old, REG, &f.backend).unwrap();
            let mut j = f.tx.read_journal().unwrap();
            let new = j.new.unwrap();
            j.phase = Phase::Restoring;
            f.tx.write_journal(j).unwrap();
            if stage >= 1 {
                rename_noreplace(&f.tx.canonical, &f.tx.retired()).unwrap();
            }
            if stage >= 2 {
                rename_noreplace(&f.tx.backup(), &f.tx.canonical).unwrap();
            }
            if stage >= 3 {
                f.backend.commit_attrs(new, f.old).unwrap();
            }
            if stage >= 4 {
                f.backend.restore_attrs(&f.tx.canonical, f.old, &j).unwrap();
                f.backend.invalidate_attrs(f.old, Some(new)).unwrap();
            }
            if stage >= 5 {
                fs::remove_file(f.tx.retired()).unwrap();
            }
            assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::None);
            assert!(f.old.matches(&fs::metadata(&f.tx.canonical).unwrap()));
            assert_eq!(
                fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
                f.old.mode
            );
            assert!(path_absent(&f.tx.dir).unwrap());
            assert!(f.backend.attrs.get().is_none());
        }
    }

    #[test]
    fn reverse_recreation_foreign_public_preserved_and_no_stale_attributes() {
        let f = Fixture::new();
        f.hide();
        f.tx.run(f.old, REG, &f.backend).unwrap();
        let mut j = f.tx.read_journal().unwrap();
        j.phase = Phase::Restoring;
        f.tx.write_journal(j).unwrap();
        rename_noreplace(&f.tx.canonical, &f.tx.retired()).unwrap();
        let foreign = f.foreign_at_public();
        assert!(f.tx.recover(&f.backend).is_err());
        assert!(f.old.matches(&fs::metadata(f.tx.backup()).unwrap()));
        f.backend.registration.set(Some(false));
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::Stale);
        assert!(foreign.matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert_eq!(
            fs::metadata(&f.tx.canonical).unwrap().permissions().mode() & 0o7777,
            0o600
        );
    }

    #[test]
    fn same_name_new_registration_cannot_discard_public_synthetic_tracking() {
        let f = Fixture::new();
        f.hide();
        f.tx.run(f.old, REG, &f.backend).unwrap();
        let j = f.tx.read_journal().unwrap();
        f.backend.registration.set(Some(false));
        assert!(f.tx.recover(&f.backend).is_err());
        assert!(j
            .new
            .unwrap()
            .matches(&fs::metadata(&f.tx.canonical).unwrap()));
        assert!(f.old.matches(&fs::metadata(f.tx.backup()).unwrap()));
        assert!(f.tx.journal_path().exists());
        f.backend.missing.set(true);
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::Stale);
        assert!(path_absent(&f.tx.canonical).unwrap());
        assert!(path_absent(&f.tx.dir).unwrap());
    }

    #[test]
    fn reverse_returned_original_is_retired_on_proven_unplug() {
        let f = Fixture::new();
        f.hide();
        f.tx.run(f.old, REG, &f.backend).unwrap();
        let mut j = f.tx.read_journal().unwrap();
        j.phase = Phase::Restoring;
        f.tx.write_journal(j).unwrap();
        rename_noreplace(&f.tx.canonical, &f.tx.retired()).unwrap();
        rename_noreplace(&f.tx.backup(), &f.tx.canonical).unwrap();
        f.backend.missing.set(true);
        assert_eq!(f.tx.recover(&f.backend).unwrap(), Recovery::Stale);
        assert!(path_absent(&f.tx.canonical).unwrap());
        assert!(path_absent(&f.tx.dir).unwrap());
    }
}
