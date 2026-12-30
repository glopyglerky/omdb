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
    syncs: AtomicUsize,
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
        self.inner.write(offset, data)?;
        if data.len() >= PAYLOAD.len() && data.windows(64).any(|window| window == &PAYLOAD[..64]) {
            self.stop("relocation");
        }
        Ok(())
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        let shrinking = len < self.inner.len()?;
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
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    let active = Arc::new(AtomicBool::new(false));
    let backend = Interrupt {
        inner: FileBackend::new(file),
        point: point.clone(),
        active: active.clone(),
        syncs: AtomicUsize::new(0),
    };
    let mut db = Database::builder()
        .set_cache_size(1024 * 1024)
        .create_with_backend(backend)
        .unwrap();
    fill(&db);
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
        active.store(true, Ordering::SeqCst);
        let mode = if point == "relocation" {
            CompactionMode::Balanced
        } else {
            CompactionMode::Trim
        };
        let result = db.compact(mode);
        if point == "full" {
            assert!(
                matches!(result, Err(CompactionError::Storage(redb::StorageError::Io(ref err))) if err.kind() == ErrorKind::StorageFull),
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
        "trim-prepare",
        "trim-publish",
        "trim-before",
        "trim-after",
        "relocation",
        "full",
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
            "batch-prepare" => verify(&path, 0, false),
            "batch-publish" => verify(&path, 16, true),
            _ => verify(&path, RECORDS - 8, false),
        }
        eprintln!("verified recovery at {point}");
    }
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
