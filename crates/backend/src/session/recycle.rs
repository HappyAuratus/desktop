//! Host-only until a platform has passed restore and no-permanent-fallback acceptance.
//! No transport operation constructs a confirmation or obtains a mover.
use super::Sessions;
use crate::{
    BackendError,
    managed_chat::{
        db, local, lock,
        recycle::{Interrupted, Preview, preview, reconcile},
        verified,
    },
    task::workspace_unavailable,
    worktree_admission::{ExclusiveTicket, Holder, WorktreeRegion},
};
use ora_db::{ManagedChat, RecycleClaim, RecycleOutcome};
use std::{fs::File, path::Path};

/// A platform must refuse an unsupported location before showing a confirmation.
pub(super) trait RecycleAdapter {
    fn supported(&self, path: &Path, bytes: u64) -> bool;
    fn recycle(&self, path: &Path) -> std::io::Result<()>;
}

pub(super) enum Origin {
    Entry {
        session: String,
        versions: Vec<(String, bool)>,
    },
    Storage,
}

/// Keep the user-approved snapshot in the host, never accept a path or manifest from a client.
pub(super) struct Confirmation {
    chat: ManagedChat,
    epoch: i64,
    inventory: Preview,
    origin: Origin,
}

struct Reservation {
    claim: RecycleClaim,
    _workspace: File,
    _physical: ExclusiveTicket,
}

impl Sessions {
    /// Take the same stable and physical permits as recovery, plus registration exclusion.
    fn reserve_recycle(
        &self,
        chat: &ManagedChat,
        epoch: i64,
    ) -> Result<Option<Reservation>, BackendError> {
        let root = &self.managed.root;
        let workspace = match lock(root, &chat.workspace_id, true) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(local(e)),
        };
        let path = verified(root, chat)?;
        let region = WorktreeRegion::directory(&path).map_err(local)?;
        let Ok(physical) = self.managed.admission.try_exclusive(
            region,
            Holder {
                kind: "session",
                id: chat.workspace_id.clone(),
                name: "Chat".into(),
                status: "recycling",
            },
        ) else {
            return Ok(None);
        };
        Ok(self
            .pool
            .claim_recycle(chat, epoch)
            .map_err(db)?
            .map(|claim| Reservation {
                claim,
                _workspace: workspace,
                _physical: physical,
            }))
    }

    /// The implementation only issues a one-use confirmation for the last known reference.
    pub(super) fn preview_recycle(
        &self,
        id: &str,
        origin: Origin,
        adapter: &impl RecycleAdapter,
    ) -> Result<Confirmation, BackendError> {
        let repo = self.managed_repo();
        let chat = repo
            .find_managed(id)
            .map_err(db)?
            .ok_or_else(workspace_unavailable)?;
        let epoch = self.pool.registration_epoch().map_err(db)?;
        // A later registration invalidates the epoch. Do not block it during enumeration.
        drop(
            self.reserve_recycle(&chat, epoch)?
                .ok_or_else(workspace_unavailable)?,
        );
        let mut ids = repo.managed_session_ids(id).map_err(db)?;
        ids.sort();
        match &origin {
            Origin::Storage if !ids.is_empty() => return Err(workspace_unavailable()),
            Origin::Entry { session, versions } => {
                let mut expected = versions
                    .iter()
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>();
                expected.sort();
                if !ids.contains(session) || ids != expected {
                    return Err(workspace_unavailable());
                }
            }
            _ => (),
        }
        let root = &self.managed.root;
        let inventory = preview(root, &chat.relative_path, &chat.identity).map_err(local)?;
        if !adapter.supported(&verified(root, &chat)?, inventory.bytes) {
            return Err(workspace_unavailable());
        }
        Ok(Confirmation {
            chat,
            epoch,
            inventory,
            origin,
        })
    }

    /// Move only after a committed intent. The caller consumes the confirmation even on failure.
    pub(super) async fn confirm_recycle(
        &self,
        confirmation: Confirmation,
        adapter: &impl RecycleAdapter,
    ) -> Result<RecycleOutcome, BackendError> {
        let Confirmation {
            chat,
            epoch,
            inventory,
            origin,
        } = confirmation;
        let mut reserved = None;
        match origin {
            Origin::Entry { session, versions } => {
                self.ensure_managed_removal_safe(&session)?;
                self.agent_runtime
                    .delete_entry_with(&session, versions, |entry, expected, now| {
                        use ora_agent_runtime::RuntimeError;
                        let guard = self
                            .reserve_recycle(&chat, epoch)
                            .map_err(|e| RuntimeError::internal("reserve chat", e))?;
                        let (deleted, staged) = self
                            .repository
                            .delete_with_recycle(
                                entry,
                                expected,
                                now,
                                guard.as_ref().map(|g| &g.claim),
                            )
                            .map_err(|e| RuntimeError::internal("delete chat entry", e))?;
                        if staged {
                            reserved = guard
                        }
                        Ok(deleted)
                    })
                    .await?;
            }
            Origin::Storage => {
                if let Some(guard) = self.reserve_recycle(&chat, epoch)?
                    && guard.claim.commit_storage().map_err(db)?
                {
                    reserved = Some(guard);
                }
            }
        }
        let Some(guard) = reserved else {
            return Ok(RecycleOutcome::Retained);
        };
        let root = &self.managed.root;
        let result = if let Ok(path) = verified(root, &chat)
            && adapter.supported(&path, inventory.bytes)
            && preview(root, &chat.relative_path, &chat.identity).is_ok_and(|p| p == inventory)
            && adapter.recycle(&path).is_ok()
            && matches!(path.try_exists(), Ok(false))
        {
            RecycleOutcome::Recycled
        } else if reconcile(root, &chat.relative_path, &chat.identity) == Interrupted::Retained {
            RecycleOutcome::Retained
        } else {
            RecycleOutcome::NeedsVerification
        };
        guard.claim.finish(result).map_err(db)?;
        Ok(result)
    }
}
