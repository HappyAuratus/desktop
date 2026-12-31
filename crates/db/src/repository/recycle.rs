//! Serialize local registration with the short, post-commit recycle window across processes.
//! Acquire the file gate before borrowing a SQLite connection, including during recovery.
use super::{ManagedChat, RepositoryPool};
use crate::DatabaseError;
use ora_utils::path::{PhysicalDirectory, canonicalize};
use rusqlite::{Connection, params};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug)]
pub(super) struct Paths {
    gate: PathBuf,
    base: PathBuf,
    chats: PathBuf,
}

pub use ora_contracts::RecycleOutcome;

pub struct RecycleRecord {
    pub workspace_id: String,
    pub relative_path: String,
    pub identity: String,
    pub state: RecycleOutcome,
}

/// A live guard, deliberately not serializable. Only the original caller can perform a move.
pub struct RecycleClaim {
    _gate: File,
    pool: RepositoryPool,
    chat: ManagedChat,
    epoch: i64,
}

/// Report unknown or conflicting locations without treating a failure as a deletion request.
fn conflict() -> DatabaseError {
    DatabaseError::ManagedRegistration(io::Error::other("unverified registration"))
}

impl Paths {
    /// Opening a fresh descriptor for each operation also coordinates independent pools.
    fn open(&self) -> Result<File, DatabaseError> {
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.gate)
            .map_err(DatabaseError::ManagedRegistration)
    }
}

impl RepositoryPool {
    /// Configure before sharing the pool with any local registration or session service.
    pub fn with_managed_paths(mut self, data: &Path, base: &Path, chats: &Path) -> Self {
        self.managed_paths = Some(Arc::new(Paths {
            gate: data.join("managed-registration.lock"),
            base: base.into(),
            chats: chats.into(),
        }));
        self
    }

    /// Compare physical identity across the wait. A live child handle prevents Windows
    /// from renaming its parent even with FILE_SHARE_DELETE, so close it before blocking.
    pub(super) fn registration(&self, local: Option<&str>) -> Result<Option<File>, DatabaseError> {
        let Some(paths) = &self.managed_paths else {
            return Ok(None);
        };
        let path = local.map(|p| paths.base.join(p));
        let observe = |p: &Path| -> io::Result<_> {
            let directory = PhysicalDirectory::open(p)?;
            Ok((
                directory.confirmation_identity(),
                std::fs::metadata(p)?.created().ok(),
            ))
        };
        let before = path.as_deref().map(observe);
        let file = paths.open()?;
        let waited = match file.try_lock_shared() {
            Ok(()) => false,
            Err(std::fs::TryLockError::WouldBlock) => {
                file.lock_shared()
                    .map_err(DatabaseError::ManagedRegistration)?;
                true
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(DatabaseError::ManagedRegistration(e));
            }
        };
        if let (Some(path), Some(before)) = (path, before)
            && (waited || path.starts_with(&paths.chats) || before.is_ok())
            && before.map_err(DatabaseError::ManagedRegistration)?
                != observe(&path).map_err(DatabaseError::ManagedRegistration)?
        {
            return Err(conflict());
        }
        Ok(Some(file))
    }

    /// Persist physical overlap while aliases still resolve. Removing the project cannot
    /// later turn a checkout or one of its ancestors into a disposable chat directory.
    pub(super) fn retain_registered(
        &self,
        db: &Connection,
        local: &str,
    ) -> Result<(), DatabaseError> {
        let Some(paths) = &self.managed_paths else {
            return Ok(());
        };
        let path = paths.base.join(local);
        let Ok(actual) = canonicalize(&path) else {
            return Ok(());
        };
        let Ok(root) = canonicalize(&paths.chats) else {
            return Ok(());
        };
        let Ok(relative) = actual.strip_prefix(root) else {
            return Ok(());
        };
        let Some(container) = relative.iter().next().and_then(|n| n.to_str()) else {
            return Ok(());
        };
        let owned = format!("{container}/work");
        if relative.starts_with(&owned) {
            db.execute("UPDATE managed_locations SET retained=1 WHERE relative_path=?1 AND retired_at IS NULL",[owned])?;
        }
        Ok(())
    }

    /// Lease paths must be read before waiting and compared again within the write transaction.
    pub(super) fn checkout(&self, lease: &str) -> Result<Option<String>, DatabaseError> {
        if self.managed_paths.is_none() {
            return Ok(None);
        }
        self.with_connection(|db| {
            Ok(db.query_row(
                "SELECT checkout_root FROM worktree_provisioning_leases WHERE id=?1",
                [lease],
                |r| r.get(0),
            )?)
        })
    }

    /// Invalidate previews even if the overlapping registration has already been retired.
    pub fn registration_epoch(&self) -> Result<i64, DatabaseError> {
        self.with_connection(|db| {
            Ok(
                db.query_row("SELECT epoch FROM managed_registration_epoch", [], |r| {
                    r.get(0)
                })?,
            )
        })
    }

    /// Never wait behind another move while holding session lifecycle or workspace locks.
    pub fn claim_recycle(
        &self,
        chat: &ManagedChat,
        epoch: i64,
    ) -> Result<Option<RecycleClaim>, DatabaseError> {
        let paths = self.managed_paths.as_ref().ok_or_else(conflict)?;
        let gate = paths.open()?;
        match gate.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(DatabaseError::ManagedRegistration(e));
            }
        }
        let claim = RecycleClaim {
            _gate: gate,
            pool: self.clone(),
            chat: chat.clone(),
            epoch,
        };
        self.with_connection(|db| Ok(claim.eligible(db)?.then_some(claim)))
    }

    /// Return outcomes separately from active conversations so restore never resurrects a chat.
    pub fn recycle_records(&self) -> Result<Vec<RecycleRecord>, DatabaseError> {
        self.with_connection(|db| {
            let mut statement = db.prepare("SELECT r.workspace_id,l.relative_path,l.identity,r.state FROM managed_recycle r
                JOIN managed_locations l ON l.location_id=r.location_id AND l.workspace_id=r.workspace_id ORDER BY r.workspace_id")?;
            Ok(statement.query_map([], |row| Ok(RecycleRecord {
                workspace_id:row.get(0)?, relative_path:row.get(1)?, identity:row.get(2)?,
                state:match row.get::<_,String>(3)?.as_str() {
                    "pending"=>RecycleOutcome::Pending, "retained"=>RecycleOutcome::Retained,
                    "recycled"=>RecycleOutcome::Recycled, _=>RecycleOutcome::NeedsVerification,
                },
            }))?.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Only observe interrupted work. A second process must never settle a live mover's intent.
    pub fn reconcile_recycles(
        &self,
        retained: impl Fn(&RecycleRecord) -> bool,
    ) -> Result<(), DatabaseError> {
        if !self
            .recycle_records()?
            .iter()
            .any(|r| r.state == RecycleOutcome::Pending)
        {
            return Ok(());
        }
        let gate = self.managed_paths.as_ref().ok_or_else(conflict)?.open()?;
        gate.lock_shared()
            .map_err(DatabaseError::ManagedRegistration)?;
        for record in self
            .recycle_records()?
            .into_iter()
            .filter(|r| r.state == RecycleOutcome::Pending)
        {
            let state = if retained(&record) {
                RecycleOutcome::Retained
            } else {
                RecycleOutcome::NeedsVerification
            };
            self.settle(&record.workspace_id, state)?;
        }
        Ok(())
    }

    /// A second completion, including one racing a restart, cannot change a terminal state.
    fn settle(&self, id: &str, outcome: RecycleOutcome) -> Result<(), DatabaseError> {
        let state = match outcome {
            RecycleOutcome::Retained => "retained",
            RecycleOutcome::Recycled => "recycled",
            RecycleOutcome::NeedsVerification => "unknown",
            RecycleOutcome::Pending => return Err(conflict()),
        };
        self.with_connection(|db| {
            db.execute(
                "UPDATE managed_recycle SET state=?2 WHERE workspace_id=?1 AND state='pending'",
                params![id, state],
            )?;
            Ok(())
        })
    }
}

impl RecycleClaim {
    /// Recheck retained ownership and both current and historical registrations inside SQLite.
    fn eligible(&self, db: &Connection) -> Result<bool, DatabaseError> {
        let c = &self.chat;
        let valid:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM managed_locations l
            JOIN workspaces w ON w.location_id=l.location_id AND w.id=l.workspace_id
            JOIN managed_chats c ON c.workspace_id=w.id
            WHERE w.id=?1 AND w.workspace_kind='managed' AND w.project_id IS NULL AND w.lifecycle='active' AND w.is_deleted=0
            AND l.relative_path=?2 AND l.identity=?3 AND l.retained=0 AND l.retired_at IS NULL
            AND c.delivery IN ('accepted','acknowledged') AND (SELECT epoch FROM managed_registration_epoch)=?4)",
            params![c.workspace_id,c.relative_path,c.identity,self.epoch],|r|r.get(0))?;
        if !valid {
            return Ok(false);
        }
        let paths = self.pool.managed_paths.as_ref().ok_or_else(conflict)?;
        let target = canonicalize(&paths.chats.join(&c.relative_path))
            .map_err(DatabaseError::ManagedRegistration)?;
        let mut roots=db.prepare("SELECT json_extract(l.locator_json,'$.path'), w.is_deleted=0 AND p.is_deleted=0
            FROM workspaces w JOIN workspace_locations l ON w.location_id=l.id JOIN projects p ON p.id=w.project_id
            WHERE l.location_kind='local_filesystem' UNION ALL SELECT checkout_root,1 FROM worktree_provisioning_leases")?;
        for row in roots.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))? {
            let (path, active) = row?;
            let path = paths.base.join(path);
            if path.starts_with(paths.chats.join(&c.relative_path)) {
                return Ok(false);
            }
            let resolved = match canonicalize(&path) {
                Ok(p) => p,
                Err(e) if !active && e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Ok(false),
            };
            if resolved.starts_with(&target) || (active && target.starts_with(&resolved)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// All branches and hidden edits count, regardless of acceptance or current visibility.
    pub(super) fn stage(&self, db: &Connection) -> Result<bool, DatabaseError> {
        if !self.eligible(db)? {
            return Ok(false);
        }
        let id = &self.chat.workspace_id;
        if db.execute(
            "UPDATE workspaces SET lifecycle='retiring' WHERE id=?1
                AND NOT EXISTS(SELECT 1 FROM sessions WHERE workspace_id=?1 AND is_deleted=0)",
            [id],
        )? != 1
        {
            return Ok(false);
        }
        db.execute("INSERT INTO managed_recycle(workspace_id,location_id,state) SELECT id,location_id,'pending' FROM workspaces WHERE id=?1",[id])?;
        Ok(true)
    }

    /// Storage management has no session to delete, but uses the same zero-reference commit.
    pub fn commit_storage(&self) -> Result<bool, DatabaseError> {
        self.pool.with_connection_mut(|db| {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let staged = self.stage(&tx)?;
            tx.commit()?;
            Ok(staged)
        })
    }

    /// Hold registration exclusion through the last file observation and outcome update.
    pub fn finish(self, state: RecycleOutcome) -> Result<(), DatabaseError> {
        self.pool.settle(&self.chat.workspace_id, state)
    }

    /// A deletion confirmation is bound to its own workspace, never an unrelated orphan.
    pub(super) fn matches(&self, db: &Connection, entry: &str) -> Result<bool, DatabaseError> {
        Ok(db.query_row("SELECT NOT EXISTS(SELECT 1 FROM sessions WHERE coalesce(entry_id,id)=?1 AND is_deleted=0 AND workspace_id<>?2)",
            params![entry,self.chat.workspace_id],|r|r.get(0))?)
    }
}
