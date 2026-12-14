//! Grouped views: per-key counts, values without multiplicities, the
//! union of keyed streams, and the reductions that rank by a function
//! of the value.

use std::cmp::Reverse;

use bogkit::{Declare, Events, GroupView, MapView, Schema, Table};

#[derive(Schema)]
struct Library {
    /// Track -> genre.
    tracks: Table<u32, String>,
    /// Track -> remix genre, for the tracks that have one.
    remixes: Table<u32, String>,
    /// (listener, track): a play.
    plays: Events<(u8, u32)>,
    /// (track, (rank, label)): a credit.
    credits: Events<(u32, (u8, String))>,
    /// Listener -> tracks played, each as often as it was.
    #[view]
    played: GroupView<u8, u32>,
    /// Listener -> tracks played, each once.
    #[view]
    heard: GroupView<u8, u32>,
    /// Track -> every genre filed under it.
    #[view]
    genres: GroupView<u32, String>,
    /// Track -> its lowest-ranked credit, the most common of those.
    #[view]
    credit: MapView<u32, (u8, String)>,
    /// Track -> its highest-ranked credit, the most common of those.
    #[view]
    last_credit: MapView<u32, (u8, String)>,
    /// Listener -> their two most played tracks, most played first.
    #[view]
    favourites: MapView<u8, Vec<u32>>,
}

impl Declare for Library {
    fn declare(b: &mut LibraryBuilder) {
        let plays = b.plays.key_by(|p| p.0).map(|p| p.1);
        b.played.define(&plays);
        b.heard.define(&plays.distinct());
        // two keyed streams, with no `key_by` to make them grouped
        b.genres.define(&b.tracks.concat(&b.remixes));
        let credits = b.credits.key_by(|c| c.0).map(|c| c.1.clone());
        b.credit
            .define(&credits.min_by_key(|(rank, _), n| (*rank, Reverse(n))));
        b.last_credit
            .define(&credits.max_by_key(|(rank, _), n| (*rank, n)));
        b.favourites.define(&plays.top_by(2, |_, n| n));
    }
}

fn play(db: &bogkit::Db<Library>, plays: &[(u8, u32)]) {
    db.write(|tx| {
        for p in plays {
            tx.plays.push(*p)?;
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn count_is_the_groups_total_multiplicity() {
    let db = Library::memory().build().unwrap();
    play(&db, &[(1, 10), (1, 10), (1, 11), (2, 10)]);
    db.read(|r| {
        // kept as a total per key
        assert_eq!(r.played.count(&1).unwrap(), 3);
        assert_eq!(r.played.count(&2).unwrap(), 1);
        assert_eq!(r.played.count(&3).unwrap(), 0);
        // counted by scanning: a distinct view keeps no totals
        assert_eq!(r.heard.count(&1).unwrap(), 2);
        assert_eq!(r.heard.count(&3).unwrap(), 0);
    });
    // and inside a transaction, over its own writes
    db.write(|tx| {
        tx.plays.push((1, 12))?;
        assert_eq!(tx.played.count(&1)?, 4);
        assert_eq!(tx.heard.count(&1)?, 3);
        Ok(())
    })
    .unwrap();
}

#[test]
fn members_are_the_values_once_each() {
    let db = Library::memory().build().unwrap();
    play(&db, &[(1, 11), (1, 10), (1, 10)]);
    db.read(|r| {
        let asc: Vec<u32> = r.played.members(&1).map(|v| v.unwrap()).collect();
        assert_eq!(asc, [10, 11]);
        let desc: Vec<u32> = r.played.members_rev(&1).map(|v| v.unwrap()).collect();
        assert_eq!(desc, [11, 10]);
        assert_eq!(r.played.members(&9).count(), 0);
    });
}

#[test]
fn keyed_streams_concat_into_a_group() {
    let db = Library::memory().build().unwrap();
    db.write(|tx| {
        tx.tracks.upsert(1, "house".into())?;
        tx.tracks.upsert(2, "dub".into())?;
        tx.remixes.upsert(1, "techno".into())
    })
    .unwrap();
    let genres =
        |k| -> Vec<String> { db.read(|r| r.genres.members(&k).map(|v| v.unwrap()).collect()) };
    assert_eq!(genres(1), ["house", "techno"]);
    assert_eq!(genres(2), ["dub"]);
    db.write(|tx| tx.tracks.remove(&1).map(drop)).unwrap();
    assert_eq!(genres(1), ["techno"]);
}

#[test]
fn min_and_max_by_key_rank_by_value_and_multiplicity() {
    let db = Library::memory().build().unwrap();
    let credit = |rank: u8, label: &str| (7u32, (rank, label.to_string()));
    db.write(|tx| {
        for c in [
            credit(1, "writer"),
            credit(1, "producer"),
            credit(1, "producer"),
            credit(2, "mixer"),
            credit(2, "engineer"),
        ] {
            tx.credits.push(c)?;
        }
        Ok(())
    })
    .unwrap();
    db.read(|r| {
        // lowest rank, then the most common of them
        assert_eq!(r.credit.get(&7).unwrap(), Some((1, "producer".into())));
        // highest rank; both appear once, so the greater value
        assert_eq!(r.last_credit.get(&7).unwrap(), Some((2, "mixer".into())));
    });
    // a tie in the ranking goes to the least value
    db.write(|tx| tx.credits.push(credit(1, "writer")).map(drop))
        .unwrap();
    db.read(|r| assert_eq!(r.credit.get(&7).unwrap(), Some((1, "producer".into()))));
    db.write(|tx| tx.credits.push(credit(1, "writer")).map(drop))
        .unwrap();
    db.read(|r| assert_eq!(r.credit.get(&7).unwrap(), Some((1, "writer".into()))));
}

#[test]
fn top_by_keeps_the_ranked_order() {
    let db = Library::memory().build().unwrap();
    play(&db, &[(1, 10), (1, 20), (1, 20), (1, 30), (1, 30), (1, 30)]);
    let favourites = || db.read(|r| r.favourites.get(&1).unwrap());
    assert_eq!(favourites(), Some(vec![30, 20]));
    // 10 overtakes 20, and ties with 30: the greater value first
    play(&db, &[(1, 10), (1, 10)]);
    assert_eq!(favourites(), Some(vec![30, 10]));
    play(&db, &[(1, 10)]);
    assert_eq!(favourites(), Some(vec![10, 30]));
    assert_eq!(db.read(|r| r.favourites.get(&2).unwrap()), None);
}

#[derive(Schema)]
struct Unfinished {
    plays: Events<(u8, u32)>,
    /// Declared, never defined.
    #[view]
    played: GroupView<u8, u32>,
}

impl Declare for Unfinished {
    fn declare(_: &mut UnfinishedBuilder) {}
}

#[test]
#[should_panic(expected = "views declared but never defined: [\"played\"]")]
fn a_view_never_defined_is_named_at_build() {
    let _ = Unfinished::memory().build();
}
