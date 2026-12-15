//! A rebuild of derived state sizes its transactions by what the rows
//! turn into, so a schema whose rows fan out wide rebuilds within the
//! same transaction limit as one whose rows do not.

use bogkit::{Declare, GroupView, MapView, Schema, Table};

/// Entries each row becomes.
const FAN_OUT: u32 = 200;
const ROWS: u32 = 2000;
const NARROW: u32 = 50_000;
const LIMIT: usize = 4 << 20;

#[derive(Schema)]
struct Wide {
    /// Rows that become one entry each, rebuilt first: by the end of
    /// them a rebuild is taking its largest steps.
    narrow: Table<u32, u32>,
    #[view]
    narrow_count: bogkit::ValueView<i64>,
    rows: Table<u32, u32>,
    /// Bucket -> (row, value), `FAN_OUT` entries a row.
    #[view]
    spread: GroupView<u32, (u32, u32)>,
    #[view]
    count: MapView<u32, i64>,
}

impl Declare for Wide {
    fn declare(b: &mut WideBuilder) {
        b.narrow_count.define(&b.narrow.count());
        let spread = b
            .rows
            .entries()
            .flat_map(|(k, v)| (0..FAN_OUT).map(|i| (i, (*k, *v))).collect::<Vec<_>>())
            .key_by(|(bucket, _)| *bucket)
            .map(|(_, row)| *row);
        b.spread.define(&spread);
        b.count.define(&spread.count());
    }
}

fn open(dir: &std::path::Path, version: u64) -> bogkit::Result<bogkit::Db<Wide>> {
    Wide::open(dir)
        .version(version)
        .options_with(|o| o.tx_memory_limit = LIMIT)
        .build()
}

#[test]
fn a_wide_fan_out_rebuilds_within_the_transaction_limit() {
    let dir = std::env::temp_dir().join(format!("bogkit-rebuild-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let db = open(&dir, 0).unwrap();
        db.write(|tx| tx.narrow.extend((0..NARROW).map(|k| (k, k))))
            .unwrap();
        // a few rows a commit: each is 200 entries, twice over
        for chunk in (0..ROWS).collect::<Vec<_>>().chunks(10) {
            db.write(|tx| tx.rows.extend(chunk.iter().map(|&k| (k, k * 3))))
                .unwrap();
        }
        // every row at once would not fit: this is what a rebuild in
        // fixed chunks of rows would attempt
        let all = db.write(|tx| tx.rows.extend((0..ROWS).map(|k| (k, k * 5))));
        assert!(matches!(all, Err(bogkit::Error::OutOfMemory(_))), "{all:?}");
    }
    // a new version: every view is rebuilt from the table
    let db = open(&dir, 1).unwrap();
    db.read(|r| {
        assert_eq!(r.narrow_count.get().unwrap(), Some(i64::from(NARROW)));
        for bucket in [0, FAN_OUT - 1] {
            assert_eq!(r.count.get(&bucket).unwrap(), Some(i64::from(ROWS)));
            assert_eq!(r.spread.count(&bucket).unwrap(), i64::from(ROWS));
        }
        let first: Vec<_> = r.spread.members(&7).take(2).map(|v| v.unwrap()).collect();
        assert_eq!(first, [(0, 0), (1, 3)]);
    });
    assert_eq!(db.stats().tx_bytes, 0);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

mod removed {
    //! A table taken out of a schema is dropped at the next open, with
    //! the views over it, unless the open refuses to.

    use bogkit::{Declare, MapView, Schema, Table};

    #[derive(Schema)]
    pub struct Before {
        pub users: Table<u32, String>,
        pub notes: Table<u32, String>,
        #[view]
        pub by_name: MapView<String, String>,
        #[view]
        pub note_count: bogkit::ValueView<i64>,
    }

    impl Declare for Before {
        fn declare(b: &mut BeforeBuilder) {
            b.by_name
                .define(&b.users.unique_key(std::clone::Clone::clone));
            b.note_count.define(&b.notes.count());
        }
    }

    /// `Before` without its notes.
    #[derive(Schema)]
    pub struct After {
        pub users: Table<u32, String>,
        #[view]
        pub by_name: MapView<String, String>,
    }

    impl Declare for After {
        fn declare(b: &mut AfterBuilder) {
            b.by_name
                .define(&b.users.unique_key(std::clone::Clone::clone));
        }
    }
}

#[test]
fn a_table_removed_from_the_schema_is_dropped_at_open() {
    use removed::{After, Before};
    let dir = std::env::temp_dir().join(format!("bogkit-removed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let db = Before::open(&dir).build().unwrap();
        db.write(|tx| {
            tx.users.upsert(1, "ann".into())?;
            tx.notes.upsert(1, "hello".into())
        })
        .unwrap();
        db.checkpoint().unwrap();
        db.write(|tx| tx.notes.upsert(2, "again".into())).unwrap();
    }
    // refused, the store stays as it was
    let kept = After::open(&dir).keep_unregistered().build();
    assert!(matches!(kept, Err(bogkit::Error::UnknownKeyspace(_))));
    {
        let db = Before::open(&dir).build().unwrap();
        assert_eq!(db.read(|r| r.note_count.get().unwrap()), Some(2));
    }
    // by default the notes go, and the rest is rebuilt and reads as before
    {
        let db = After::open(&dir).build().unwrap();
        db.read(|r| {
            assert_eq!(r.users.get(&1).unwrap().as_deref(), Some("ann"));
            assert!(r.by_name.contains(&"ann".to_string()).unwrap());
        });
    }
    drop(After::open(&dir).keep_unregistered().build().unwrap());
    // put back, the table is empty
    let db = Before::open(&dir).build().unwrap();
    db.read(|r| {
        assert_eq!(r.notes.iter().count(), 0);
        assert_eq!(r.note_count.get().unwrap(), None);
        assert_eq!(r.users.get(&1).unwrap().as_deref(), Some("ann"));
    });
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
