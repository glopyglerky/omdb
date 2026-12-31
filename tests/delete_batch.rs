mod maintenance_support;

use redb::backends::InMemoryBackend;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use std::num::NonZeroUsize;
use std::ops::Bound::{Excluded, Included, Unbounded};

const TABLE: TableDefinition<u64, u64> = TableDefinition::new("data");

fn database() -> Database {
    Database::builder()
        .create_with_backend(InMemoryBackend::new())
        .unwrap()
}

#[test]
fn every_match_pattern_and_batch_boundary() {
    let db = database();
    for mask in 0..64u64 {
        for limit in 1..=7 {
            let txn = db.begin_write().unwrap();
            let mut table = txn.open_table(TABLE).unwrap();
            for key in 0..8 {
                table.insert(key, key + 100).unwrap();
            }
            let mut lower = Included(1);
            let mut visited = vec![];
            let mut removed = 0;
            loop {
                let batch = table
                    .delete_batch(
                        (lower, Included(6)),
                        NonZeroUsize::new(limit).unwrap(),
                        |k, v| {
                            assert_eq!(v, k + 100);
                            visited.push(k);
                            mask & (1 << (k - 1)) != 0
                        },
                    )
                    .unwrap();
                assert!(batch.examined() <= limit);
                removed += batch.removed();
                let Some(key) = batch.resume_after() else {
                    assert!(batch.examined() < limit);
                    break;
                };
                assert_eq!(Some(&key), visited.last());
                lower = Excluded(key);
            }
            assert_eq!(visited, (1..=6).collect::<Vec<_>>());
            assert_eq!(removed, mask.count_ones() as usize);
            for key in 0..8 {
                let keep = key == 0 || key == 7 || mask & (1 << (key - 1)) == 0;
                assert_eq!(table.get(key).unwrap().is_some(), keep);
            }
            drop(table);
            txn.abort().unwrap();
        }
    }
}

#[test]
fn sparse_batches_resume_after_commit_and_reopen() {
    const DATA: TableDefinition<&str, &[u8]> = TableDefinition::new("payload");
    const POSITION: TableDefinition<(), &str> = TableDefinition::new("cursor");
    let file = maintenance_support::create_tempfile();
    let db = Database::create(file.path()).unwrap();
    let txn = db.begin_write().unwrap();
    {
        let mut table = txn.open_table(DATA).unwrap();
        for i in 0..512 {
            table
                .insert(format!("{i:03}").as_str(), &[1u8; 256][..])
                .unwrap();
        }
    }
    txn.commit().unwrap();
    for commit in [false, true] {
        let txn = db.begin_write().unwrap();
        let batch = txn
            .open_table(DATA)
            .unwrap()
            .delete_batch(.., NonZeroUsize::new(128).unwrap(), |k, _| k == "127")
            .unwrap();
        assert_eq!(batch.removed(), 1);
        txn.open_table(POSITION)
            .unwrap()
            .insert((), batch.resume_after().unwrap())
            .unwrap();
        if commit {
            txn.commit().unwrap();
        } else {
            txn.abort().unwrap();
        }
    }
    db.close().unwrap();
    let db = Database::open(file.path()).unwrap();
    let txn = db.begin_write().unwrap();
    let cursor = txn.open_table(POSITION).unwrap();
    let key = cursor.get(()).unwrap().unwrap();
    let batch = txn
        .open_table(DATA)
        .unwrap()
        .delete_batch(
            (Excluded(key.value()), Unbounded),
            NonZeroUsize::new(128).unwrap(),
            |_, _| false,
        )
        .unwrap();
    assert_eq!(batch.examined(), 128);
    assert_eq!(batch.removed(), 0);
    assert_eq!(batch.resume_after(), Some("255"));
    drop(key);
    drop(cursor);
    txn.commit().unwrap();
    let table = db.begin_read().unwrap().open_table(DATA).unwrap();
    assert!(table.get("127").unwrap().is_none());
    assert_eq!(table.get("128").unwrap().unwrap().value(), [1u8; 256]);
}

#[cfg(not(target_os = "wasi"))]
#[test]
fn panic_cannot_commit_partial_batch() {
    let db = database();
    let txn = db.begin_write().unwrap();
    {
        let mut table = txn.open_table(TABLE).unwrap();
        table.insert(0, 0).unwrap();
        table.insert(1, 1).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            table
                .delete_batch(.., NonZeroUsize::new(2).unwrap(), |k, _| {
                    assert_eq!(k, 0);
                    true
                })
                .unwrap()
        }));
        assert!(result.is_err());
    }
    assert!(matches!(
        txn.commit(),
        Err(redb::CommitError::TransactionPoisoned)
    ));
}
