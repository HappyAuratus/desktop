use super::Migration;

/// Record the decision before leaving SQLite. No durable row grants permission to move files.
pub fn migration() -> Migration {
    Migration::new("0043", &[
        "CREATE TABLE managed_recycle (
            workspace_id TEXT PRIMARY KEY NOT NULL REFERENCES managed_chats(workspace_id),
            location_id TEXT NOT NULL REFERENCES managed_locations(location_id),
            state TEXT NOT NULL CHECK(state IN ('pending','retained','unknown','recycled'))
        );
        CREATE TABLE managed_registration_epoch (epoch INTEGER NOT NULL);
        INSERT INTO managed_registration_epoch VALUES(0);
        CREATE TRIGGER managed_registered AFTER INSERT ON workspaces WHEN NEW.project_id IS NOT NULL
        BEGIN UPDATE managed_registration_epoch SET epoch=epoch+1; END;
        CREATE TRIGGER managed_unregistered AFTER UPDATE OF is_deleted,location_id ON workspaces WHEN NEW.project_id IS NOT NULL
        BEGIN UPDATE managed_registration_epoch SET epoch=epoch+1; END;
        CREATE TRIGGER managed_provisioning AFTER INSERT ON worktree_provisioning_leases
        BEGIN UPDATE managed_registration_epoch SET epoch=epoch+1; END;"
    ], &[
        "CREATE TEMP TABLE prevent_recycle_loss(n INTEGER CHECK(n=0));
         INSERT INTO prevent_recycle_loss SELECT count(*) FROM managed_recycle;
         DROP TABLE temp.prevent_recycle_loss;
         DROP TRIGGER managed_provisioning;
         DROP TRIGGER managed_unregistered;
         DROP TRIGGER managed_registered;
         DROP TABLE managed_registration_epoch;
         DROP TABLE managed_recycle;"
    ])
}
