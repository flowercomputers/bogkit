//! Point reads of checkpointed data from many threads at once: what the
//! block cache costs under contention.
//!
//!     cargo run --release --example read_bench -- [mode] [threads...]
//!
//! Prints reads a second for each thread count (1 2 4 8 16 by default).
//! The modes:
//!
//!   uniform  every key as likely as any other, the table within the
//!            cache: every read a hit, spread over the whole cache
//!   hot      the same, but all reads go to a few blocks: every thread
//!            wants the same entries
//!   cold     a cache a twelfth of the table: most reads miss and evict

use std::time::{Duration, Instant};

use bogkit::schema::{Declare, Schema, Table};

#[derive(Schema)]
struct Bench {
    rows: Table<u32, u64>,
}

impl Declare for Bench {
    fn declare(_: &mut BenchBuilder) {}
}

const RUN: Duration = Duration::from_secs(2);

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mode = match args.first().map(String::as_str) {
        Some("uniform" | "hot" | "cold") => args.remove(0),
        _ => "uniform".into(),
    };
    let threads: Vec<usize> = args
        .iter()
        .map(|a| a.parse().expect("a thread count"))
        .collect();
    let threads = if threads.is_empty() {
        vec![1, 2, 4, 8, 16]
    } else {
        threads
    };
    // a row is about 24 bytes in a table: 24 MiB, or 190 MiB cold, so
    // that the cold cache is still large enough to be sharded
    let rows: u32 = if mode == "cold" { 8_000_000 } else { 1_000_000 };
    let cache = if mode == "cold" { 16 << 20 } else { 256 << 20 };
    let keys = if mode == "hot" { 1000 } else { rows as u64 };

    let dir = std::env::temp_dir().join(format!("bogkit-read-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Bench::open(&dir)
        .options_with(|o| o.cache_size = cache)
        .build()
        .unwrap();
    for chunk in (0..rows).collect::<Vec<_>>().chunks(50_000) {
        db.write(|tx| tx.rows.extend(chunk.iter().map(|&i| (i, i as u64))))
            .unwrap();
    }
    db.store().checkpoint().unwrap();

    for n in threads {
        let read = |seed: u64| {
            db.read(|r| {
                let (mut x, mut done) = (seed, 0u64);
                let start = Instant::now();
                while start.elapsed() < RUN {
                    for _ in 0..1000 {
                        // xorshift
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        let k = (x % keys) as u32;
                        assert_eq!(r.rows.get(&k).unwrap(), Some(k as u64));
                    }
                    done += 1000;
                }
                done
            })
        };
        let total: u64 = std::thread::scope(|s| {
            let hs: Vec<_> = (0..n)
                .map(|t| s.spawn(move || read(0x9E37_79B9 + t as u64)))
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).sum()
        });
        let per_sec = total as f64 / RUN.as_secs_f64();
        println!(
            "{n:>3} threads  {:>10.0} reads/s  {:>9.0} per thread",
            per_sec,
            per_sec / n as f64
        );
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
