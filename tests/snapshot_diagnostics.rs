mod maintenance_support;

use redb::{Database, Durability, ReadableDatabase, SnapshotKind, TableDefinition};
#[cfg(not(target_os = "wasi"))]
use std::thread;

const TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("snapshots");

fn fill(db: &Database) {
    let txn = db.begin_write().unwrap();
    {
        let mut table = txn.open_table(TABLE).unwrap();
        for k in 0..32 {
            table.insert(k, &[1u8; 9000][..]).unwrap();
        }
    }
    txn.commit().unwrap();
}

#[test]
fn default_counts_are_independent_of_tracking() {
    let file = maintenance_support::create_tempfile();
    let db = Database::create(file.path()).unwrap();
    let first = db.begin_read().unwrap();
    let second = db.begin_read().unwrap();
    let txn = db.begin_write().unwrap();
    let id = txn.persistent_savepoint().unwrap();
    txn.commit().unwrap();
    let status = db.snapshot_diagnostics(10);
    assert!(!status.tracking_enabled);
    assert!(status.snapshots.is_empty());
    assert_eq!(status.total, 3);
    assert!(status.oldest_transaction_id.is_some());
    drop((first, second));
    assert_eq!(db.snapshot_diagnostics(0).total, 1);
    db.close().unwrap();
    let db = Database::open(file.path()).unwrap();
    assert_eq!(db.snapshot_diagnostics(0).total, 1);
    let txn = db.begin_write().unwrap();
    assert!(txn.delete_persistent_savepoint(id).unwrap());
    txn.commit().unwrap();
    assert_eq!(db.snapshot_diagnostics(0).total, 0);
    db.close().unwrap();

    let db = Database::builder()
        .set_snapshot_tracking(true)
        .open_read_only(file.path())
        .unwrap();
    let read = db.begin_read().unwrap();
    let status = db.snapshot_diagnostics(1);
    assert!(status.tracking_enabled);
    assert_eq!(status.total, 1);
    assert_eq!(status.snapshots[0].kind, SnapshotKind::Reader);
    drop(read);
    assert_eq!(db.snapshot_diagnostics(1).total, 0);
}

#[cfg(not(target_os = "wasi"))]
#[test]
fn concurrent_readers_and_owned_guards_are_individually_visible() {
    let f = maintenance_support::create_tempfile();
    let db = Database::builder()
        .set_snapshot_tracking(true)
        .create(f.path())
        .unwrap();
    fill(&db);
    let first = db.begin_read().unwrap();
    let (guard, owner) = thread::scope(|s| {
        s.spawn(|| {
            let read = db.begin_read().unwrap();
            let table = read.open_table(TABLE).unwrap();
            (table.get_owned(1).unwrap().unwrap(), thread::current().id())
        })
        .join()
        .unwrap()
    });
    let before = db.snapshot_diagnostics(2);
    assert_eq!(before.total, 2);
    assert_eq!(
        before.snapshots[0].transaction_id,
        before.snapshots[1].transaction_id
    );
    assert_ne!(
        before.snapshots[0].registration_id,
        before.snapshots[1].registration_id
    );
    assert_eq!(before.snapshots[1].created_by, Some(owner));
    assert_eq!(before.snapshots[1].kind, SnapshotKind::Reader);
    assert!(before.snapshots[0].age.unwrap() >= before.snapshots[1].age.unwrap());
    assert!(db.snapshot_diagnostics(0).snapshots.is_empty());
    assert_eq!(db.snapshot_diagnostics(1).snapshots.len(), 1);
    drop(first);
    let txn = db.begin_write().unwrap();
    assert!(matches!(
        db.try_begin_write(),
        Err(redb::TransactionError::WouldBlock)
    ));
    let status = db.snapshot_diagnostics(8);
    assert!(status.writer_active && status.writer_transaction_id.is_some());
    assert_eq!(status.snapshots.len(), 1);
    assert_eq!(
        status.snapshots[0].registration_id,
        before.snapshots[1].registration_id
    );
    assert!(status.snapshots[0].age.unwrap() >= before.snapshots[1].age.unwrap());
    txn.open_table(TABLE).unwrap().retain(|_, _| false).unwrap();
    txn.commit().unwrap();
    assert_eq!(guard.value(), [1u8; 9000]);
    let mut txn = db.begin_write().unwrap();
    assert!(txn.pinned_space(0).unwrap().truncated);
    let partial = txn.pinned_space(1).unwrap();
    assert_eq!(partial.allocations, 1);
    assert!(partial.truncated);
    let full = txn.pinned_space(1024).unwrap();
    assert_eq!(full.oldest_transaction_id, before.oldest_transaction_id);
    assert!(!full.truncated);
    assert!(full.bytes >= 32 * 16384);
    assert_eq!(
        txn.pinned_space(full.allocations).unwrap().bytes,
        full.bytes
    );
    eprintln!("pinned {full:?}, first allocation {partial:?}");
    drop(guard);
    assert_eq!(db.snapshot_diagnostics(1).total, 0);
    assert_eq!(txn.pinned_space(1).unwrap().bytes, 0);
    txn.commit().unwrap();
    assert!(!db.snapshot_diagnostics(0).writer_active);
}

#[test]
fn savepoint_transfer_abort_invalidation_and_reopen() {
    let f = maintenance_support::create_tempfile();
    let db = Database::builder()
        .set_snapshot_tracking(true)
        .create(f.path())
        .unwrap();
    let txn = db.begin_write().unwrap();
    txn.persistent_savepoint().unwrap();
    txn.abort().unwrap();
    assert_eq!(db.snapshot_diagnostics(1).total, 0);
    let txn = db.begin_write().unwrap();
    let persistent = txn.persistent_savepoint().unwrap();
    let ephemeral = txn.ephemeral_savepoint().unwrap();
    txn.commit().unwrap();
    let pins = db.snapshot_diagnostics(2);
    assert_eq!(pins.total, 2);
    assert_eq!(
        pins.snapshots[0].kind,
        SnapshotKind::PersistentSavepoint(persistent)
    );
    assert!(matches!(
        pins.snapshots[1].kind,
        SnapshotKind::EphemeralSavepoint(_)
    ));
    assert!(pins.snapshots[0].age.is_some());
    let mut txn = db.begin_write().unwrap();
    let handle = txn.get_persistent_savepoint(persistent).unwrap();
    txn.restore_savepoint(&handle).unwrap();
    txn.commit().unwrap();
    assert!(matches!(
        db.snapshot_diagnostics(2).snapshots[1].kind,
        SnapshotKind::InvalidatedSavepoint(_)
    ));
    drop(ephemeral);
    drop(handle);
    assert_eq!(db.snapshot_diagnostics(1).total, 1);
    db.close().unwrap();
    let db = Database::builder()
        .set_snapshot_tracking(true)
        .open(f.path())
        .unwrap();
    let pins = db.snapshot_diagnostics(1);
    assert_eq!(pins.total, 1);
    assert_eq!(
        pins.snapshots[0].kind,
        SnapshotKind::PersistentSavepoint(persistent)
    );
    assert!(pins.snapshots[0].age.is_none());
    assert!(pins.snapshots[0].created_by.is_none());
    for commit in [false, true] {
        let txn = db.begin_write().unwrap();
        assert!(txn.delete_persistent_savepoint(persistent).unwrap());
        assert_eq!(db.snapshot_diagnostics(0).total, 1);
        if commit {
            txn.commit().unwrap();
        } else {
            txn.abort().unwrap();
        }
    }
    assert_eq!(db.snapshot_diagnostics(0).total, 0);
}

#[test]
fn non_durable_frees_are_included_but_ancestors_are_not_readers() {
    let file = maintenance_support::create_tempfile();
    let db = Database::create(file.path()).unwrap();
    fill(&db);
    let mut txn = db.begin_write().unwrap();
    txn.set_durability(Durability::None).unwrap();
    txn.open_table(TABLE).unwrap().retain(|_, _| false).unwrap();
    txn.commit().unwrap();
    let pins = db.snapshot_diagnostics(10);
    assert_eq!(pins.total, 0);
    assert!(pins.pending_non_durable_commits > 0);
    let mut txn = db.begin_write().unwrap();
    let full = txn.pinned_space(1024).unwrap();
    assert!(full.bytes >= 32 * 16384);
    assert!(!full.truncated);
    txn.commit().unwrap();
}
