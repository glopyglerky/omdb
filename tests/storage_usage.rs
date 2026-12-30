mod maintenance_support;

use redb::backends::InMemoryBackend;
use redb::{
    CompactionMode, Database, ReadOnlyDatabase, ReadableDatabase, ReadableTable, StorageUsage,
    TableDefinition,
};
use tempfile::NamedTempFile;

const TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("data");

fn check_storage(db: &impl ReadableDatabase, file: &NamedTempFile) -> StorageUsage {
    let usage = db.storage_usage().unwrap();
    let metadata = file.as_file().metadata().unwrap();
    assert_eq!(usage.length, metadata.len());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(usage.allocated_block_bytes, Some(metadata.blocks() * 512));
    }
    usage
}

#[test]
fn unavailable_blocks_are_unknown_even_if_length_decreases() {
    let db = Database::builder()
        .create_with_backend(InMemoryBackend::new())
        .unwrap();
    let usage = db.storage_usage().unwrap();
    assert!(usage.length > 0);
    assert_eq!(usage.allocated_block_bytes, None);
    assert_eq!(
        usage.reclaimed_block_bytes_since(StorageUsage {
            length: usage.length * 2,
            allocated_block_bytes: Some(1)
        }),
        None
    );
}

#[test]
fn reusable_pages_are_distinct_from_fragmentation_and_file_blocks() {
    let file = maintenance_support::create_tempfile();
    let mut db = Database::create(file.path()).unwrap();
    let txn = db.begin_write().unwrap();
    {
        let mut table = txn.open_table(TABLE).unwrap();
        for k in 0..256 {
            table.insert(k, &[0x55; 9000][..]).unwrap();
        }
    }
    txn.commit().unwrap();
    let txn = db.begin_write().unwrap();
    txn.open_table(TABLE)
        .unwrap()
        .retain(|k, _| k >= 240)
        .unwrap();
    txn.commit().unwrap();
    db.begin_write().unwrap().commit().unwrap();
    let before = check_storage(&db, &file);
    let txn = db.begin_write().unwrap();
    let capacity = txn.allocation_stats().unwrap();
    let stats = txn.stats().unwrap();
    assert_eq!(stats.allocated_bytes(), capacity.allocated_bytes);
    assert_eq!(stats.reusable_bytes(), capacity.reusable_bytes);
    assert_eq!(
        capacity.allocated_bytes + capacity.reusable_bytes + capacity.header_bytes,
        before.length
    );
    assert_eq!(stats.stored_bytes(), 16 * (9000 + 8));
    assert!(stats.metadata_bytes() > 0);
    assert!(stats.internal_fragmented_bytes() > 0);
    assert_eq!(
        stats.fragmented_bytes(),
        stats.internal_fragmented_bytes() + stats.reusable_bytes()
    );
    assert!(capacity.reusable_bytes >= 240 * 16384);
    assert!(capacity.estimated_trim_bytes < capacity.reusable_bytes);
    // An allocation can consume reusable pages without growing the backing file.
    txn.open_table(TABLE)
        .unwrap()
        .insert(0, &[1; 9000][..])
        .unwrap();
    assert!(txn.allocation_stats().unwrap().reusable_bytes < capacity.reusable_bytes);
    assert_eq!(check_storage(&db, &file).length, before.length);
    txn.abort().unwrap();
    let txn = db.begin_write().unwrap();
    assert_eq!(txn.allocation_stats().unwrap(), capacity);
    txn.abort().unwrap();
    assert!(db.compact(CompactionMode::Balanced).unwrap());
    let after = check_storage(&db, &file);
    assert!(after.length < before.length);
    let blocks_freed = after.reclaimed_block_bytes_since(before);
    eprintln!(
        "before={before:?}, capacity={capacity:?}, after={after:?}, block reduction={blocks_freed:?}"
    );
    #[cfg(unix)]
    assert_eq!(
        blocks_freed,
        Some(
            before
                .allocated_block_bytes
                .unwrap()
                .saturating_sub(after.allocated_block_bytes.unwrap())
        )
    );
    assert!(db.check_integrity().unwrap());
    db.close().unwrap();
    let reader = ReadOnlyDatabase::open(file.path()).unwrap();
    check_storage(&reader, &file);
    let data = reader.begin_read().unwrap().open_table(TABLE).unwrap();
    for k in 0..256 {
        let entry = data.get(k).unwrap();
        if k < 240 {
            assert!(entry.is_none());
        } else {
            assert_eq!(entry.unwrap().value(), [0x55; 9000]);
        }
    }
}
