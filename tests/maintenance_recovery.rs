//! Interrupt actual file operations in a child. The parent verifies the reopened
//! database, including all values and the progress marker of the interrupted batch.
#![cfg(not(target_os = "wasi"))]

use redb::backends::FileBackend;
use redb::{
    BackendError, CompactionError, CompactionMode, Database, ReadableDatabase, ReadableTable,
    StorageBackend, TableDefinition,
};
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::num::NonZeroUsize;
use std::path::Path;
use std::process::{self, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const DATA: TableDefinition<u64, &[u8]> = TableDefinition::new("data");
const DEST: TableDefinition<u64, &[u8]> = TableDefinition::new("destination");
const CURSOR: TableDefinition<(), u64> = TableDefinition::new("position");
const STOPPED: i32 = 87;
const RECORDS: u64 = 128;
const PAYLOAD: &[u8] = &[0xA5; 9000];

#[derive(Debug)]
struct Interrupt {
    inner: FileBackend,
    point: String,
    active: Arc<AtomicBool>,
    syncs: Arc<AtomicUsize>,
    lost_write: AtomicBool,
}

impl Interrupt {
    fn stop(&self, point: &str) {
        if self.active.load(Ordering::SeqCst) && self.point == point {
            process::exit(STOPPED);
        }
    }
}

impl StorageBackend for Interrupt {
    fn len(&self) -> Result<u64, BackendError> {
        self.inner.len()
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.inner.read(offset, out)
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        if self.active.load(Ordering::SeqCst) && self.point == "full" {
            return Err(std::io::Error::from(ErrorKind::StorageFull).into());
        }
        if self.point.ends_with("-power-loss") && self.syncs.load(Ordering::SeqCst) == 1 {
            // Lose every write acknowledged since the last successful flush.
            // Terminate at the next flush, before it can promise durability.
            self.lost_write.store(true, Ordering::SeqCst);
            return Ok(());
        }
        self.inner.write(offset, data)?;
        if data.len() >= PAYLOAD.len() && data.windows(64).any(|window| window == &PAYLOAD[..64]) {
            self.stop("relocation");
        }
        Ok(())
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        let current = self.inner.len()?;
        let shrinking = len < current;
        if self.active.load(Ordering::SeqCst) {
            if shrinking && self.point == "disconnect" {
                return Err(std::io::Error::from(ErrorKind::NotConnected).into());
            }
            if len > current && self.point == "no-growth" {
                return Err(std::io::Error::from(ErrorKind::StorageFull).into());
            }
        }
        if shrinking {
            self.stop("trim-before");
        }
        self.inner.set_len(len)?;
        if shrinking {
            self.stop("trim-after");
        }
        Ok(())
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        if self.lost_write.load(Ordering::SeqCst) {
            process::exit(STOPPED);
        }
        self.inner.sync_data()?;
        if self.active.load(Ordering::SeqCst) {
            let sync = self.syncs.fetch_add(1, Ordering::SeqCst) + 1;
            if sync == 1 {
                self.stop("batch-prepare");
                self.stop("trim-prepare");
            } else if sync == 2 {
                self.stop("batch-publish");
                self.stop("trim-publish");
            }
        }
        Ok(())
    }
}

fn fill(db: &Database) {
    // With a one-phase baseline, repair may legitimately select a fully
    // written newer secondary. Use two phases to make the boundary exact.
    let mut txn = db.begin_write().unwrap();
    txn.set_two_phase_commit(true);
    {
        let mut table = txn.open_table(DATA).unwrap();
        for i in 0..RECORDS {
            table.insert(i, PAYLOAD).unwrap();
        }
    }
    txn.open_table(DEST).unwrap();
    txn.open_table(CURSOR).unwrap();
    txn.commit().unwrap();
}

fn remove_prefix(db: &Database) {
    let txn = db.begin_write().unwrap();
    txn.open_table(DATA)
        .unwrap()
        .retain(|k, _| k >= RECORDS - 8)
        .unwrap();
    txn.commit().unwrap();
}

#[test]
fn interrupt_child() {
    let Some(path) = std::env::var_os("REDB_MAINTENANCE_TEST_FILE") else {
        return;
    };
    let point = std::env::var("REDB_MAINTENANCE_TEST_POINT").unwrap();
    let legacy = std::env::var_os("REDB_MAINTENANCE_TEST_LEGACY").is_some();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(!legacy)
        .open(path)
        .unwrap();
    let active = Arc::new(AtomicBool::new(false));
    let syncs = Arc::new(AtomicUsize::new(0));
    let backend = Interrupt {
        inner: FileBackend::new(file),
        point: point.clone(),
        active: active.clone(),
        syncs: syncs.clone(),
        lost_write: AtomicBool::new(false),
    };
    let mut db = Database::builder()
        .set_cache_size(1024 * 1024)
        .create_with_backend(backend)
        .unwrap();
    if !legacy {
        fill(&db);
    }
    if point.starts_with("batch-") {
        let mut txn = db.begin_write().unwrap();
        txn.set_two_phase_commit(true);
        {
            let mut dest = txn.open_table(DEST).unwrap();
            let batch = txn
                .open_table(DATA)
                .unwrap()
                .delete_batch(.., NonZeroUsize::new(16).unwrap(), |k, v| {
                    dest.insert(k, v).unwrap();
                    true
                })
                .unwrap();
            txn.open_table(CURSOR)
                .unwrap()
                .insert((), batch.resume_after().unwrap())
                .unwrap();
        }
        active.store(true, Ordering::SeqCst);
        txn.commit().unwrap();
    } else {
        remove_prefix(&db);
        if legacy {
            // A closed legacy file has no growth reserve. Move the survivors
            // into reusable low pages so truncation has a real free tail.
            let txn = db.begin_write().unwrap();
            {
                let mut table = txn.open_table(DATA).unwrap();
                for key in RECORDS - 8..RECORDS {
                    table.insert(key, PAYLOAD).unwrap();
                }
            }
            txn.commit().unwrap();
            db.begin_write().unwrap().commit().unwrap();
        }
        active.store(true, Ordering::SeqCst);
        let mode = if point == "relocation" {
            CompactionMode::Balanced
        } else {
            CompactionMode::Trim
        };
        let result = db.compact(mode);
        if point == "no-growth" {
            assert!(result.unwrap());
            assert_eq!(syncs.load(Ordering::SeqCst), 2);
            process::exit(STOPPED);
        }
        if point == "full" || point == "disconnect" {
            let kind = if point == "full" {
                ErrorKind::StorageFull
            } else {
                assert_eq!(syncs.load(Ordering::SeqCst), 2);
                ErrorKind::NotConnected
            };
            assert!(
                matches!(result, Err(CompactionError::Storage(redb::StorageError::Io(ref err))) if err.kind() == kind),
                "{result:?}"
            );
            assert!(db.begin_write().is_err());
            process::exit(STOPPED);
        }
        result.unwrap();
    }
    panic!("fault point was not reached: {point}");
}

fn verify(path: &Path, removed: u64, migrated: bool) {
    let mut db = Database::builder()
        .set_check_integrity_on_open(true)
        .open(path)
        .unwrap();
    assert!(db.check_integrity().unwrap());
    let read = db.begin_read().unwrap();
    let source = read.open_table(DATA).unwrap();
    let dest = read.open_table(DEST).unwrap();
    let cursor = read.open_table(CURSOR).unwrap();
    assert_eq!(
        cursor.get(()).unwrap().map(|v| v.value()),
        migrated.then_some(15)
    );
    for key in 0..RECORDS {
        let src = source.get(key).unwrap();
        let dst = dest.get(key).unwrap();
        assert_eq!(
            src.as_ref().map(|v| v.value()),
            (key >= removed).then_some(PAYLOAD)
        );
        assert_eq!(
            dst.as_ref().map(|v| v.value()),
            (migrated && key < removed).then_some(PAYLOAD)
        );
    }
}

#[test]
fn interrupted_move_and_compaction_recover() {
    for point in [
        "batch-prepare",
        "batch-publish",
        "batch-power-loss",
        "trim-prepare",
        "trim-publish",
        "trim-power-loss",
        "trim-before",
        "trim-after",
        "relocation",
        "full",
        "disconnect",
        "no-growth",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("interrupted.redb");
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "interrupt_child", "--nocapture"])
            .env("REDB_MAINTENANCE_TEST_FILE", &path)
            .env("REDB_MAINTENANCE_TEST_POINT", point)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(STOPPED), "{point}");
        match point {
            "batch-prepare" | "batch-power-loss" => verify(&path, 0, false),
            "batch-publish" => verify(&path, 16, true),
            _ => verify(&path, RECORDS - 8, false),
        }
        eprintln!("verified recovery at {point}");
    }
}

#[test]
fn v2_upgrade_recovers_interrupted_maintenance_and_preserves_downgrade() {
    use redb2_6::ReadableTableMetadata as _;

    const OLD_DATA: redb2_6::TableDefinition<u64, &[u8]> = redb2_6::TableDefinition::new("data");
    const OLD_DEST: redb2_6::TableDefinition<u64, &[u8]> =
        redb2_6::TableDefinition::new("destination");
    const OLD_CURSOR: redb2_6::TableDefinition<(), u64> = redb2_6::TableDefinition::new("position");

    let dir = tempfile::tempdir().unwrap();
    let backup = dir.path().join("v2-backup.redb");
    {
        // The default in 2.6 is v2. Do not substitute a freshly created v3 file.
        let db = redb2_6::Database::create(&backup).unwrap();
        let mut txn = db.begin_write().unwrap();
        txn.set_two_phase_commit(true);
        {
            let mut table = txn.open_table(OLD_DATA).unwrap();
            for key in 0..RECORDS {
                table.insert(key, PAYLOAD).unwrap();
            }
        }
        txn.open_table(OLD_DEST).unwrap();
        txn.open_table(OLD_CURSOR).unwrap();
        txn.commit().unwrap();
    }
    let original = fs::read(&backup).unwrap();
    assert!(matches!(
        Database::open(&backup),
        Err(redb::DatabaseError::UpgradeRequired(2))
    ));
    assert!(matches!(
        Database::builder()
            .set_check_integrity_on_open(true)
            .open_read_only(&backup),
        Err(redb::DatabaseError::UpgradeRequired(2))
    ));
    assert_eq!(fs::read(&backup).unwrap(), original);

    let upgraded = dir.path().join("upgraded.redb");
    fs::copy(&backup, &upgraded).unwrap();
    {
        let mut db = redb2_6::Database::open(&upgraded).unwrap();
        assert!(db.upgrade().unwrap());
        assert!(!db.upgrade().unwrap());
        assert!(db.check_integrity().unwrap());
    }
    verify(&upgraded, 0, false);

    for point in [
        "trim-prepare",
        "trim-publish",
        "trim-power-loss",
        "trim-before",
        "trim-after",
        "full",
        "disconnect",
        "no-growth",
    ] {
        let path = dir.path().join(format!("{point}.redb"));
        fs::copy(&upgraded, &path).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "interrupt_child", "--nocapture"])
            .env("REDB_MAINTENANCE_TEST_FILE", &path)
            .env("REDB_MAINTENANCE_TEST_POINT", point)
            .env("REDB_MAINTENANCE_TEST_LEGACY", "1")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(STOPPED), "{point}");
        let interrupted = fs::read(&path).unwrap();
        assert!(matches!(
            Database::builder()
                .set_check_integrity_on_open(true)
                .open_read_only(&path),
            Err(redb::DatabaseError::RepairAborted)
                | Err(redb::DatabaseError::Storage(redb::StorageError::Corrupted(
                    _
                )))
        ));
        assert_eq!(fs::read(&path).unwrap(), interrupted);
        verify(&path, RECORDS - 8, false);

        // Export to v2 rather than opening the modified v3 file with 2.6:
        // newer allocator metadata is not an in-place downgrade contract.
        let downgraded = dir.path().join(format!("{point}-v2.redb"));
        {
            let current = redb::ReadOnlyDatabase::open(&path).unwrap();
            let read = current.begin_read().unwrap();
            let source = read.open_table(DATA).unwrap();
            let old = redb2_6::Database::create(&downgraded).unwrap();
            let mut next = RECORDS - 8;
            while next < RECORDS {
                let txn = old.begin_write().unwrap();
                {
                    let mut table = txn.open_table(OLD_DATA).unwrap();
                    // Bound each export transaction independently of database size.
                    for key in next..(next + 2).min(RECORDS) {
                        let value = source.get(key).unwrap().unwrap();
                        table.insert(key, value.value()).unwrap();
                    }
                }
                txn.open_table(OLD_DEST).unwrap();
                txn.open_table(OLD_CURSOR).unwrap();
                txn.commit().unwrap();
                next += 2;
            }
        }
        {
            let mut db = redb2_6::Database::open(&downgraded).unwrap();
            assert!(db.check_integrity().unwrap());
            {
                let txn = db.begin_read().unwrap();
                let table = txn.open_table(OLD_DATA).unwrap();
                assert_eq!(table.len().unwrap(), 8);
                for key in 0..RECORDS {
                    assert_eq!(
                        table.get(key).unwrap().as_ref().map(|v| v.value()),
                        (key >= RECORDS - 8).then_some(PAYLOAD)
                    );
                }
                assert_eq!(txn.open_table(OLD_DEST).unwrap().len().unwrap(), 0);
                assert_eq!(txn.open_table(OLD_CURSOR).unwrap().len().unwrap(), 0);
            }
            let txn = db.begin_write().unwrap();
            txn.open_table(OLD_DATA)
                .unwrap()
                .insert(RECORDS, PAYLOAD)
                .unwrap();
            txn.commit().unwrap();
            // Prove the exported file really was v2, then round-trip the old write.
            assert!(db.upgrade().unwrap());
        }
        let db = Database::open(&downgraded).unwrap();
        assert_eq!(
            db.begin_read()
                .unwrap()
                .open_table(DATA)
                .unwrap()
                .get(RECORDS)
                .unwrap()
                .unwrap()
                .value(),
            PAYLOAD
        );
        db.close().unwrap();
        eprintln!("verified v2 upgrade, recovery and exported v2 read/write downgrade at {point}");
    }

    let restored = dir.path().join("restored-v2.redb");
    fs::copy(&backup, &restored).unwrap();
    {
        let mut db = redb2_6::Database::open(&restored).unwrap();
        assert!(db.check_integrity().unwrap());
        let txn = db.begin_read().unwrap();
        let table = txn.open_table(OLD_DATA).unwrap();
        assert_eq!(table.len().unwrap(), RECORDS);
        for key in 0..RECORDS {
            assert_eq!(table.get(key).unwrap().unwrap().value(), PAYLOAD);
        }
    }
    assert_eq!(fs::read(&backup).unwrap(), original);
}

#[test]
fn trim_preserves_exclusivity_and_a_restorable_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("active.redb");
    let backup = dir.path().join("backup.redb");
    let restored = dir.path().join("restored.redb");
    let db = Database::create(&path).unwrap();
    fill(&db);
    db.close().unwrap();
    fs::copy(&path, &backup).unwrap();
    let mut db = Database::open(&path).unwrap();
    let reader = db.begin_read().unwrap();
    remove_prefix(&db);
    assert!(matches!(
        db.compact(CompactionMode::Trim),
        Err(CompactionError::TransactionInProgress)
    ));
    assert_eq!(
        reader
            .open_table(DATA)
            .unwrap()
            .get(0)
            .unwrap()
            .unwrap()
            .value(),
        PAYLOAD
    );
    drop(reader);
    let txn = db.begin_write().unwrap();
    let pin = txn.ephemeral_savepoint().unwrap();
    txn.abort().unwrap();
    assert!(matches!(
        db.compact(CompactionMode::Trim),
        Err(CompactionError::EphemeralSavepointExists)
    ));
    drop(pin);
    let before = db.storage_usage().unwrap();
    let shrunk = db.compact(CompactionMode::Trim).unwrap();
    let after = db.storage_usage().unwrap();
    assert_eq!(shrunk, after.length < before.length);
    eprintln!("trim {before:?} -> {after:?}");
    db.close().unwrap();
    verify(&path, RECORDS - 8, false);
    fs::copy(&backup, &restored).unwrap();
    verify(&restored, 0, false);
    OpenOptions::new()
        .write(true)
        .open(&restored)
        .unwrap()
        .set_len(256)
        .unwrap();
    assert!(
        Database::builder()
            .set_check_integrity_on_open(true)
            .open(restored)
            .is_err()
    );
    verify(&backup, 0, false);
}

#[cfg(any(target_os = "linux", target_vendor = "apple", windows))]
#[test]
fn peer_pins_bound_reclamation_and_block_trim() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.redb");
    let mut builder = Database::builder();
    builder
        .set_concurrency_mode(redb::ConcurrencyMode::MultiWriter)
        .set_snapshot_tracking(true);
    let mut db = builder.create(&path).unwrap();
    fill(&db);
    let peer = builder.open(&path).unwrap();
    let reader = peer.begin_read().unwrap();
    remove_prefix(&db);
    assert_eq!(db.snapshot_diagnostics(1).total, 0);
    let mut txn = db.try_begin_write().unwrap();
    let pinned = txn.pinned_space(1024).unwrap();
    assert_eq!(
        pinned.oldest_transaction_id,
        peer.snapshot_diagnostics(1).oldest_transaction_id
    );
    assert!(!pinned.truncated);
    assert!(pinned.bytes >= (RECORDS - 8) * 16384);
    assert!(matches!(
        peer.try_begin_write(),
        Err(redb::TransactionError::WouldBlock)
    ));
    txn.abort().unwrap();
    assert!(matches!(
        db.compact(CompactionMode::Trim),
        Err(CompactionError::TransactionInProgress)
    ));
    drop(reader);
    let txn = peer.begin_write().unwrap();
    let id = txn.persistent_savepoint().unwrap();
    txn.commit().unwrap();
    assert!(matches!(
        db.compact(CompactionMode::Trim),
        Err(CompactionError::PersistentSavepointExists)
    ));
    let status = db.snapshot_diagnostics(1);
    assert_eq!(
        status.snapshots[0].kind,
        redb::SnapshotKind::PersistentSavepoint(id)
    );
    assert!(status.snapshots[0].age.is_none());
    let txn = peer.begin_write().unwrap();
    assert!(txn.delete_persistent_savepoint(id).unwrap());
    txn.commit().unwrap();
    db.compact(CompactionMode::Trim).unwrap();
    assert_eq!(db.snapshot_diagnostics(0).total, 0);
    peer.begin_write().unwrap().commit().unwrap();
    peer.close().unwrap();
    db.close().unwrap();
    verify(&path, RECORDS - 8, false);
}
