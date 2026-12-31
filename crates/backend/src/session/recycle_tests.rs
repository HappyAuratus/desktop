use super::*;
use crate::session::recycle::{Origin, RecycleAdapter};
use ora_db::RecycleOutcome::*;
use pretty_assertions::assert_eq;
use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Bin(PathBuf, AtomicUsize);
impl RecycleAdapter for Bin {
    /// Only test directories created by this fixture can be moved.
    fn supported(&self, path: &Path, bytes: u64) -> bool {
        path.starts_with(self.0.parent().unwrap()) && bytes < 1024
    }
    /// Model a recoverable, same-volume move without accessing the host recycle bin.
    fn recycle(&self, path: &Path) -> std::io::Result<()> {
        self.1.fetch_add(1, Ordering::SeqCst);
        fs::rename(path, &self.0)
    }
}

/// Seed an accepted conversation using the same durable ownership as a normal start.
fn seed(sessions: &Sessions) -> (String, PathBuf) {
    let root = &sessions.managed.root;
    let (relative, identity) = crate::managed_chat::allocate(root).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let repo = sessions.managed_repo();
    repo.create_managed("intent", &id, &relative, &identity)
        .unwrap();
    repo.mark_managed_used(&id, &identity).unwrap();
    sessions
        .repository
        .create_session(Session::new(
            SessionId::new("m"),
            WorkspaceId::new(id.clone()),
            AgentRef::parse("ora-space.fixture").unwrap(),
            "provider",
            ora_domain::SessionStatus::Stopped,
            ora_domain::SessionMcpSelection::Automatic,
            AuditFields::new(1, 1, false),
        ))
        .unwrap();
    assert!(repo.mark_managed_sending("intent", "m").unwrap());
    repo.mark_managed_accepted("intent", "m").unwrap();
    let path = root.join(relative);
    fs::write(path.join("manual"), "keep").unwrap();
    (id, path)
}

/// Confirm exactly the one stopped entry in the fixture.
fn entry() -> Origin {
    Origin::Entry {
        session: "m".into(),
        versions: vec![("m".into(), false)],
    }
}

#[test]
fn both_origins_retire_once_and_user_restore_does_not_revive_the_chat() {
    run_test(async {
        for storage in [false, true] {
            let tmp = TempDir::new().unwrap();
            let bin = Bin(tmp.path().join("bin"), AtomicUsize::new(0));
            let open = || Backend::open(backend_paths(tmp.path(), tmp.path())).unwrap();
            let (id, path) = {
                let backend = open();
                let sessions = backend.sessions();
                let (id, path) = seed(&sessions);
                assert!(
                    sessions
                        .preview_recycle(&id, Origin::Storage, &bin)
                        .is_err()
                );
                let origin = if storage {
                    sessions
                        .delete(DeleteSessionRequest {
                            session_id: "m".into(),
                            expected_versions: Some(vec![("m".into(), false)]),
                        })
                        .await
                        .unwrap();
                    assert!(path.exists());
                    Origin::Storage
                } else {
                    entry()
                };
                let preview = sessions.preview_recycle(&id, origin, &bin).unwrap();
                assert_eq!(
                    sessions.confirm_recycle(preview, &bin).await.unwrap(),
                    Recycled
                );
                assert!(!path.exists());
                assert_eq!(sessions.pool.recycle_records().unwrap()[0].state, Recycled);
                (id, path)
            };
            fs::rename(&bin.0, &path).unwrap();
            let backend = open();
            let sessions = backend.sessions();
            assert_eq!(sessions.pool.recycle_records().unwrap()[0].state, Recycled);
            assert!(sessions.managed_repo().find_managed(&id).unwrap().is_none());
            assert!(
                sessions
                    .preview_recycle(&id, Origin::Storage, &bin)
                    .is_err()
            );
            assert_eq!(fs::read(path.join("manual")).unwrap(), b"keep");
            let list = sessions
                .list_managed(ListManagedRequest {
                    measure: Some(true),
                })
                .await
                .unwrap();
            assert!(list.chats.is_empty());
            assert_eq!(list.recycle_results.unwrap()[0].state, Recycled);
            assert_eq!(bin.1.load(Ordering::SeqCst), 1);
        }
    });
}

#[test]
fn changed_inventory_and_busy_workspace_never_invoke_the_mover() {
    run_test(async {
        for busy in [false, true] {
            let tmp = TempDir::new().unwrap();
            let backend = Backend::open(backend_paths(tmp.path(), tmp.path())).unwrap();
            let sessions = backend.sessions();
            let bin = Bin(tmp.path().join("bin"), AtomicUsize::new(0));
            let (id, path) = seed(&sessions);
            let preview = sessions.preview_recycle(&id, entry(), &bin).unwrap();
            let _lease = busy
                .then(|| crate::managed_chat::lock(&sessions.managed.root, &id, false).unwrap());
            if !busy {
                fs::write(path.join("extra"), "more").unwrap()
            }
            assert_eq!(
                sessions.confirm_recycle(preview, &bin).await.unwrap(),
                Retained
            );
            assert!(
                sessions
                    .managed_repo()
                    .managed_session_ids(&id)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(sessions.pool.recycle_records().unwrap().is_empty(), busy);
            assert_eq!(bin.1.load(Ordering::SeqCst), 0);
            assert!(path.join("manual").exists());
        }
    });
}

#[test]
fn interrupted_commit_is_observed_on_open_without_replaying_a_move() {
    run_test(async {
        for replace in [false, true] {
            let tmp = TempDir::new().unwrap();
            let open = || Backend::open(backend_paths(tmp.path(), tmp.path())).unwrap();
            let path = {
                let backend = open();
                let sessions = backend.sessions();
                let (id, path) = seed(&sessions);
                let chat = sessions.managed_repo().find_managed(&id).unwrap().unwrap();
                let guard = sessions
                    .pool
                    .claim_recycle(&chat, sessions.pool.registration_epoch().unwrap())
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    sessions
                        .repository
                        .delete_with_recycle("m", &[("m".into(), false)], 2, Some(&guard))
                        .unwrap(),
                    (true, true)
                );
                path
            };
            if replace {
                fs::rename(&path, tmp.path().join("original")).unwrap();
                fs::create_dir(&path).unwrap();
                fs::write(path.join("manual"), "replacement").unwrap();
            }
            for _ in 0..2 {
                let backend = open();
                let sessions = backend.sessions();
                assert_eq!(
                    sessions.pool.recycle_records().unwrap()[0].state,
                    if replace { NeedsVerification } else { Retained }
                );
                assert!(path.join("manual").exists());
            }
        }
    });
}

/// Validate the production lifecycle against GIO, never a desktop user's trash.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires GIO and a private same-filesystem temporary HOME"]
fn linux_gio_restores_the_exact_directory_and_refuses_unusable_trash() {
    struct Gio(PathBuf, bool);
    impl RecycleAdapter for Gio {
        fn supported(&self, path: &Path, _: u64) -> bool {
            path.starts_with(&self.0)
        }
        fn recycle(&self, path: &Path) -> std::io::Result<()> {
            let data = self.0.join("data");
            if self.1 {
                fs::write(&data, "blocked")?
            } else {
                fs::create_dir(&data)?
            }
            let status = std::process::Command::new("gio")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &self.0)
                .env("XDG_DATA_HOME", data)
                .env("GIO_USE_VFS", "local")
                .arg("trash")
                .arg(path)
                .status()?;
            if status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other("trash unavailable"))
            }
        }
    }
    run_test(async {
        for blocked in [false, true] {
            let tmp = TempDir::new().unwrap();
            let backend = Backend::open(backend_paths(tmp.path(), tmp.path())).unwrap();
            let sessions = backend.sessions();
            let (id, path) = seed(&sessions);
            let original = ora_utils::path::PhysicalDirectory::open(&path).unwrap();
            let adapter = Gio(tmp.path().into(), blocked);
            let preview = sessions.preview_recycle(&id, entry(), &adapter).unwrap();
            let result = sessions.confirm_recycle(preview, &adapter).await.unwrap();
            if blocked {
                assert_eq!(result, Retained)
            } else {
                assert_eq!(result, Recycled);
                let trash = tmp.path().join("data/Trash");
                let info = fs::read_to_string(trash.join("info/work.trashinfo")).unwrap();
                assert!(
                    info.lines()
                        .any(|line| line == format!("Path={}", path.display()))
                );
                assert!(!path.exists());
                fs::rename(trash.join("files/work"), &path).unwrap();
            }
            assert_eq!(
                original,
                ora_utils::path::PhysicalDirectory::open(&path).unwrap()
            );
            assert_eq!(fs::read(path.join("manual")).unwrap(), b"keep");
        }
    });
}

/// Register using the actual project and worktree transactions, including the provisioning lease.
fn register(pool: ora_db::RepositoryPool, path: &Path, tree: bool) -> bool {
    use ora_application::{ProjectRepository, TaskWorkspaceCommit, WorkspaceCommitOutcome};
    use ora_domain::{
        Project, ProjectId, Task, TaskId, WorkspaceLocation, Worktree, WorktreeActivity,
        WorktreeBaseline, WorktreeProvisioningLease, WorktreeProvisioningLeaseId,
    };
    let project = ProjectId::new("p");
    let audit = AuditFields::new(10, 10, false);
    if !tree {
        return ora_db::SqliteProjectRepository::new(pool)
            .create_project(
                Project::new(project, "test", audit),
                WorkspaceLocation::local_filesystem(path.to_string_lossy()),
            )
            .is_ok();
    }
    let workspace = WorkspaceId::new("checkout");
    let lease = WorktreeProvisioningLease::new(
        WorktreeProvisioningLeaseId::new("lease"),
        project.clone(),
        workspace.clone(),
        path.to_string_lossy().into_owned(),
        path.to_string_lossy().into_owned(),
        "ora/test",
        60000,
        10,
    );
    if ora_db::SqliteWorktreeProvisioningLeaseRepository::new(pool.clone())
        .create_lease(&lease)
        .is_err()
    {
        return false;
    }
    let task = Task::new(
        TaskId::new("task"),
        project,
        workspace.clone(),
        "test",
        audit.clone(),
    );
    let worktree = Worktree::new(
        workspace,
        Some("ora/test".into()),
        WorktreeBaseline::recorded("base").unwrap(),
        WorktreeActivity::Active,
        audit,
    );
    matches!(
        ora_db::SqliteTaskWorkspaceRepository::new(pool)
            .commit_worktree_task(&task, &worktree, &lease.id),
        Ok(WorkspaceCommitOutcome::Committed)
    )
}

struct RacingBin {
    pool: ora_db::RepositoryPool,
    checkout: PathBuf,
    destination: PathBuf,
    tree: bool,
    worker: std::sync::Mutex<Option<std::thread::JoinHandle<bool>>>,
}

impl RecycleAdapter for RacingBin {
    fn supported(&self, path: &Path, _: u64) -> bool {
        path.starts_with(self.destination.parent().unwrap())
    }
    /// Registration must block while a post-commit mover owns the gate, not a SQLite write lock.
    fn recycle(&self, path: &Path) -> std::io::Result<()> {
        let pool = self.pool.clone();
        assert_eq!(pool.recycle_records().unwrap()[0].state, Pending);
        let checkout = self.checkout.clone();
        let tree = self.tree;
        let (start, ready) = std::sync::mpsc::sync_channel(0);
        let (finish, done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            start.send(()).unwrap();
            let success = register(pool, &checkout, tree);
            let _ = finish.send(());
            success
        });
        ready.recv().unwrap();
        assert!(matches!(
            done.recv_timeout(std::time::Duration::from_millis(80)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        *self.worker.lock().unwrap() = Some(worker);
        fs::rename(path, &self.destination)
    }
}

#[test]
fn recycle_serializes_both_registration_kinds_and_revalidates_three_overlap_directions() {
    run_test(async {
        for storage in [false, true] {
            for tree in [false, true] {
                for first in [false, true] {
                    for depth in 0..3 {
                        let tmp = TempDir::new().unwrap();
                        let backend = Backend::open(backend_paths(tmp.path(), tmp.path())).unwrap();
                        let sessions = backend.sessions();
                        let (id, path) = seed(&sessions);
                        let child = path.join("child");
                        fs::create_dir(&child).unwrap();
                        let checkout =
                            [path.clone(), path.parent().unwrap().to_owned(), child][depth].clone();
                        if tree {
                            let project = tmp.path().join("project");
                            fs::create_dir(&project).unwrap();
                            assert!(register(sessions.pool.clone(), &project, false));
                        }
                        let bin = RacingBin {
                            pool: sessions.pool.clone(),
                            checkout: checkout.clone(),
                            destination: tmp.path().join("bin"),
                            tree,
                            worker: Default::default(),
                        };
                        let origin = if storage {
                            sessions
                                .delete(DeleteSessionRequest {
                                    session_id: "m".into(),
                                    expected_versions: Some(vec![("m".into(), false)]),
                                })
                                .await
                                .unwrap();
                            Origin::Storage
                        } else {
                            entry()
                        };
                        let confirmation = sessions.preview_recycle(&id, origin, &bin).unwrap();
                        if first {
                            assert!(register(sessions.pool.clone(), &checkout, tree));
                            assert_eq!(
                                sessions.confirm_recycle(confirmation, &bin).await.unwrap(),
                                Retained
                            );
                            assert!(path.join("manual").exists());
                            assert!(
                                sessions
                                    .preview_recycle(&id, Origin::Storage, &bin)
                                    .is_err()
                            );
                            assert!(sessions.pool.recycle_records().unwrap().is_empty());
                        } else {
                            assert_eq!(
                                sessions.confirm_recycle(confirmation, &bin).await.unwrap(),
                                Recycled
                            );
                            let registered =
                                bin.worker.into_inner().unwrap().unwrap().join().unwrap();
                            assert_eq!(
                                registered,
                                depth == 1,
                                "tree={tree} storage={storage} depth={depth}"
                            );
                            assert_eq!(fs::read(bin.destination.join("manual")).unwrap(), b"keep");
                        }
                    }
                }
            }
        }
    })
}
