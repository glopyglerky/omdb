# Reading tables created with chrono_v0_4

This fork follows [upstream redb](https://github.com/cberner/redb/commit/b3e8ab8ecfe08b8b39e45abf69caac35405391f2)
in removing optional Chrono support after [RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543.html).
Existing files retain their original bytes. If you never enabled this feature, no migration is needed.

1. Close writers, make a backup and work on an independent copy. Record row counts, key ranges
   and representative records from the old application before changing its dependencies.
2. Remove `chrono_v0_4` from the redb features in your manifest. Replace the old key and value
   types in each table definition with local wrappers like those below. Preserve the table name,
   any outer types such as tuples or options, the type names, widths and comparison order.
3. Open the copy read-only. Compare counts, boundary lookups, iteration order and representative
   values with the original. Check negative years, fractional seconds and offsets where applicable.
4. To change the encoding, write the converted rows to a separate table or file with its own type
   name. Detect duplicate keys and reject unrepresentable dates or times. Commit, reopen and verify
   the destination before switching readers and writers. Keep the original for rollback.

## Original layout

Integers use little-endian byte order. Compare decoded fields in the order shown. Comparing raw
byte strings can silently miss keys when a search crosses a page boundary.

| Type name | Bytes | Encoding and key order |
| --- | ---: | --- |
| `chrono::NaiveDate` | 6 | Signed 32-bit year, one-byte month and one-byte day |
| `chrono::NaiveTime` | 7 | Unsigned 24-bit seconds since midnight, unsigned 32-bit nanoseconds |
| `chrono::NaiveDateTime` | 13 | Date followed by time |
| `chrono::FixedOffset` | 4 | Signed 32-bit seconds east of UTC |
| `chrono::DateTime<chrono::FixedOffset>` | 17 | UTC date and time followed by the offset. Compare only the first 13 bytes as a decoded UTC date and time. |

Preserve leap-second values. The nanosecond field can reach 1,999,999,999.
Two offset timestamps representing the same instant compare equal even when the stored offsets differ.

## Read-only example

Adapt the table definition to your schema. The example uses a table named `dates` with
`NaiveDate` as both key and value. The wrappers keep the original bytes so applications
can check the fields before converting them to another time library. They assume a valid
database produced by the old implementation. Validate dates, offsets and times before
constructing new values.

```rust
use redb::{
    Key, ReadOnlyDatabase, ReadableDatabase, ReadableTable, TableDefinition, TypeName, Value,
};
use std::cmp::Ordering;

fn date_key(data: &[u8]) -> (i32, u8, u8) {
    (
        i32::from_le_bytes(data[..4].try_into().unwrap()),
        data[4],
        data[5],
    )
}
fn time_key(data: &[u8]) -> (u32, u32) {
    (
        u32::from_le_bytes([data[0], data[1], data[2], 0]),
        u32::from_le_bytes(data[3..7].try_into().unwrap()),
    )
}
type StampKey = ((i32, u8, u8), (u32, u32));
fn stamp_key(data: &[u8]) -> StampKey {
    (date_key(data), time_key(&data[6..]))
}
fn offset_key(data: &[u8]) -> i32 {
    i32::from_le_bytes(data.try_into().unwrap())
}
macro_rules! legacy {
    ($t:ident, $name:literal, $len:literal, $key:ident) => {
        #[derive(Debug, Copy, Clone)]
        pub struct $t([u8; $len]);
        impl Value for $t {
            type SelfType<'a> = Self;
            type AsBytes<'a> = [u8; $len];
            fn fixed_width() -> Option<usize> {
                Some($len)
            }
            fn from_bytes<'a>(bytes: &'a [u8]) -> Self::SelfType<'a>
            where
                Self: 'a,
            {
                Self(bytes.try_into().unwrap())
            }
            fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
            where
                Self: 'b,
            {
                value.0
            }
            fn type_name() -> TypeName {
                TypeName::new($name)
            }
        }
        impl Key for $t {
            fn compare(left: &[u8], right: &[u8]) -> Ordering {
                $key(left).cmp(&$key(right))
            }
        }
    };
}
legacy!(Date, "chrono::NaiveDate", 6, date_key);
legacy!(Time, "chrono::NaiveTime", 7, time_key);
legacy!(Stamp, "chrono::NaiveDateTime", 13, stamp_key);
legacy!(
    Zoned,
    "chrono::DateTime<chrono::FixedOffset>",
    17,
    stamp_key
);
legacy!(Offset, "chrono::FixedOffset", 4, offset_key);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("expected a database copy")?;
    let db = ReadOnlyDatabase::open(path)?;
    let txn = db.begin_read()?;
    // Match the original table's name, key type and value type.
    let table = txn.open_table(TableDefinition::<Date, Date>::new("dates"))?;
    for row in table.iter()? {
        let (key, value) = row?;
        let ymd = date_key(&key.value().0);
        println!("{ymd:?} -> {:?}", date_key(&value.value().0));
    }
    Ok(())
}
```
