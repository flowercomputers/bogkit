//! Doc spaces: numbering, set indexes, columns and links, against
//! brute force over the tables they index.

use std::collections::{BTreeMap, BTreeSet};

use bogkit::{
    Codec, Declare, Id, Schema, Table,
    search::{Bitmap, Column, Container, Doc, Docs, Link, RangeIndex, RankedSetIndex, SetIndex},
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Codec)]
struct Artist {
    name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Codec)]
struct Album {
    title: String,
    year: u32,
    genres: Vec<String>,
    by: Vec<Id<Artist>>,
}

/// The doc spaces.
struct Albums;
struct Artists;
/// An album's genres one per row, by place in its list.
struct Tags;

#[derive(Schema)]
struct Catalog {
    artists: Table<Id<Artist>, Artist>,
    albums: Table<Id<Album>, Album>,
    #[view]
    docs: Docs<Albums, Id<Album>, Album>,
    #[view]
    people: Docs<Artists, Id<Artist>, Artist>,
    #[view]
    genres: RankedSetIndex<Albums, String>,
    #[view]
    years: RangeIndex<Albums, u32>,
    #[view]
    year: Column<Albums, u32>,
    #[view]
    title: Column<Albums, String>,
    #[view]
    credits: Link<Albums, Artists>,
    #[view]
    tags: Docs<Tags, (Id<Album>, u32), String>,
    #[view]
    tagged: SetIndex<Tags, String>,
}

impl Declare for Catalog {
    fn declare(b: &mut CatalogBuilder) {
        b.docs.define(&b.albums);
        b.people.define(&b.artists);
        b.genres
            .define(&*b.docs, |(_, a): &(Id<Album>, Album)| a.genres.clone());
        b.years
            .define(&*b.docs, |(_, a): &(Id<Album>, Album)| [a.year]);
        b.year
            .define(&*b.docs, |(_, a): &(Id<Album>, Album)| Some(a.year));
        b.title.define(&*b.docs, |(_, a): &(Id<Album>, Album)| {
            (!a.title.is_empty()).then(|| a.title.clone())
        });
        let pairs = b
            .docs
            .grouped()
            .flat_map(|(_, a)| a.by.clone())
            .entries()
            .key_by(|(_, artist)| *artist)
            .map(|(album, _)| *album)
            .with(b.people.by_key(), |_, album, artist| (*album, *artist))
            .values()
            .key_by(|(album, _)| *album)
            .map(|(_, artist)| *artist);
        b.credits.define(&pairs);
        // a row per place in an album's list: never two rows of a key
        let tags = b.albums.entries().flat_map(|(id, a)| {
            let at = a.genres.iter().enumerate();
            at.map(|(i, g)| ((*id, i as u32), g.clone()))
                .collect::<Vec<_>>()
        });
        b.tags
            .define_unique(&tags.key_by(|(k, _)| *k).map(|(_, g)| g.clone()));
        b.tagged
            .define(&*b.tags, |(_, g): &((Id<Album>, u32), String)| [g.clone()]);
    }
}

type Db = bogkit::Db<Catalog>;

/// A small deterministic generator.
struct Rng(u64);
impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

const GENRES: [&str; 6] = ["jazz", "rock", "folk", "noise", "dub", "pop"];

fn random_album(rng: &mut Rng, artists: &[Id<Artist>], n: u64) -> Album {
    let mut genres = Vec::new();
    for _ in 0..rng.next(4) {
        // repeats on purpose: a doc is in a value's set once
        genres.push(GENRES[rng.next(6) as usize].to_string());
    }
    let mut by = Vec::new();
    for _ in 0..rng.next(3) {
        by.push(artists[rng.next(artists.len() as u64) as usize]);
    }
    Album {
        title: if rng.next(10) == 0 {
            String::new()
        } else {
            format!("album {n}")
        },
        year: 1950 + rng.next(60) as u32,
        genres,
        by,
    }
}

/// Every read of every index agrees with the tables.
fn check(db: &Db) {
    db.read(|r| {
        let albums: BTreeMap<Id<Album>, Album> = r.albums.iter().collect::<Result<_, _>>().unwrap();
        let docs = &r.docs;
        assert_eq!(docs.len().unwrap(), albums.len() as u64);

        // numbering: a bijection between keys and live docs
        let live = docs.live().unwrap();
        assert_eq!(live.len(), albums.len() as u64);
        let mut of: BTreeMap<Id<Album>, Doc<Albums>> = BTreeMap::new();
        for id in albums.keys() {
            let doc = docs.doc(id).unwrap().expect("a present key has a doc");
            assert!(live.contains(doc));
            assert!(doc.number() < docs.bound().unwrap());
            assert_eq!(docs.key(doc).unwrap(), Some(*id));
            of.insert(*id, doc);
        }
        let set = |ids: &mut dyn Iterator<Item = &Id<Album>>| -> Bitmap<Albums> {
            ids.map(|id| of[id]).collect()
        };

        // set index
        let mut sizes: Vec<(String, u64)> = Vec::new();
        for g in GENRES {
            let want = set(&mut albums
                .iter()
                .filter(|(_, a)| a.genres.iter().any(|x| x == g))
                .map(|(id, _)| id));
            let got = r.genres.get(&g.to_string()).unwrap();
            assert_eq!(got, want, "genre {g}");
            assert_eq!(r.genres.len(&g.to_string()).unwrap(), want.len());
            if !want.is_empty() {
                sizes.push((g.to_string(), want.len()));
            }
        }
        let mut by_value = sizes.clone();
        by_value.sort();
        assert_eq!(r.genres.values(..).unwrap(), by_value);
        sizes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        assert_eq!(r.genres.top(3).unwrap(), sizes[..sizes.len().min(3)]);
        let two = r
            .genres
            .any([&"jazz".to_string(), &"dub".to_string()])
            .unwrap();
        let want = set(&mut albums
            .iter()
            .filter(|(_, a)| a.genres.iter().any(|x| x == "jazz" || x == "dub"))
            .map(|(id, _)| id));
        assert_eq!(two, want);

        // range index, and counts under a filter
        let sixties = r.years.range(1960..1970).unwrap();
        let want = set(&mut albums
            .iter()
            .filter(|(_, a)| (1960..1970).contains(&a.year))
            .map(|(id, _)| id));
        assert_eq!(sixties, want);
        let mut within: Vec<(String, u64)> = GENRES
            .iter()
            .map(|g| {
                let n = albums
                    .values()
                    .filter(|a| (1960..1970).contains(&a.year))
                    .filter(|a| a.genres.iter().any(|x| x == g))
                    .count();
                (g.to_string(), n as u64)
            })
            .filter(|c| c.1 > 0)
            .collect();
        within.sort();
        assert_eq!(r.genres.counts_in(.., &sixties).unwrap(), within);
        for (g, n) in &within {
            assert_eq!(r.genres.count_in(g, &sixties).unwrap(), *n);
        }
        within.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        assert_eq!(
            r.genres.top_in(2, &sixties).unwrap(),
            within[..within.len().min(2)]
        );

        // a set index taken apart a container at a time
        let mut chunked: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        let mut order = Vec::new();
        r.genres
            .each_chunk(.., false, |g, hi, c| {
                if order.last() != Some(g) {
                    order.push(g.clone());
                }
                let docs = chunked.entry(g.clone()).or_default();
                c.for_each(|lo| {
                    docs.insert((u32::from(hi) << 16) | u32::from(lo));
                });
                true
            })
            .unwrap();
        assert_eq!(
            order,
            by_value.iter().map(|v| v.0.clone()).collect::<Vec<_>>()
        );
        for (g, docs) in &chunked {
            let got: BTreeSet<u32> = r
                .genres
                .get(g)
                .unwrap()
                .iter()
                .map(bogkit::search::Doc::number)
                .collect();
            assert_eq!(&got, docs, "chunks of {g}");
        }
        let mut last = None;
        r.genres
            .each_chunk(.., true, |g, _, _| {
                last = Some(g.clone());
                false
            })
            .unwrap();
        assert_eq!(last, by_value.last().map(|v| v.0.clone()));
        let mut early = Vec::new();
        r.years
            .each_chunk(1960..1970, false, |y, _, _| {
                early.push(*y);
                true
            })
            .unwrap();
        assert!(early.windows(2).all(|w| w[0] <= w[1]));
        assert!(early.iter().all(|y| (1960..1970).contains(y)));
        assert_eq!(
            sixties.containers(),
            sixties
                .iter()
                .map(|d| d.number() >> 16)
                .collect::<BTreeSet<_>>()
                .len()
        );

        // a space numbered from rows made unique by construction
        let mut tags: BTreeMap<(Id<Album>, u32), String> = BTreeMap::new();
        for (id, a) in &albums {
            for (i, g) in a.genres.iter().enumerate() {
                tags.insert((*id, i as u32), g.clone());
            }
        }
        assert_eq!(r.tags.len().unwrap(), tags.len() as u64);
        let mut tag_of: BTreeMap<Doc<Tags>, String> = BTreeMap::new();
        for (key, g) in &tags {
            let doc = r.tags.doc(key).unwrap().expect("each row numbered");
            assert_eq!(r.tags.key(doc).unwrap(), Some(*key));
            tag_of.insert(doc, g.clone());
        }
        for g in GENRES {
            let want: Bitmap<Tags> = tag_of
                .iter()
                .filter(|(_, x)| *x == g)
                .map(|(d, _)| *d)
                .collect();
            assert_eq!(r.tagged.get(&g.to_string()).unwrap(), want, "tag {g}");
        }

        // columns
        let mut year = r.year.cursor();
        let mut title = r.title.cursor();
        for (id, a) in &albums {
            assert_eq!(year.get(of[id]).unwrap(), Some(&a.year));
            let want = (!a.title.is_empty()).then_some(&a.title);
            assert_eq!(title.get(of[id]).unwrap(), want);
            assert_eq!(r.title.get(of[id]).unwrap().as_ref(), want);
        }

        // link
        let mut pairs: BTreeSet<(Doc<Albums>, Doc<Artists>)> = BTreeSet::new();
        for (id, a) in &albums {
            for artist in &a.by {
                // an artist since deleted has no doc, and so no link
                if let Some(p) = r.people.doc(artist).unwrap() {
                    pairs.insert((of[id], p));
                }
            }
        }
        let up = r.credits.up(&sixties).unwrap();
        let want: Bitmap<Artists> = pairs
            .iter()
            .filter(|(c, _)| sixties.contains(*c))
            .map(|(_, p)| *p)
            .collect();
        assert_eq!(up, want);
        let some: Bitmap<Artists> = r.people.live().unwrap().iter().step_by(3).collect();
        let down = r.credits.down(&some).unwrap();
        let want: Bitmap<Albums> = pairs
            .iter()
            .filter(|(_, p)| some.contains(*p))
            .map(|(c, _)| *c)
            .collect();
        assert_eq!(down, want);
        for id in albums.keys() {
            let want: Vec<Doc<Artists>> = pairs
                .iter()
                .filter(|(c, _)| *c == of[id])
                .map(|(_, p)| *p)
                .collect();
            let got = r.credits.parents().get(of[id]).unwrap().unwrap_or_default();
            assert_eq!(got, want);
        }
    });
}

#[test]
fn indexes_follow_the_tables() {
    let dir = std::env::temp_dir().join(format!("bogkit-docs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut rng = Rng(7);
    let mut live: Vec<Id<Album>> = Vec::new();
    let mut artists: Vec<Id<Artist>>;
    {
        let db = Catalog::open(&dir).build().unwrap();
        artists = db
            .write(|tx| {
                tx.artists.insert_all((0..40).map(|i| Artist {
                    name: format!("artist {i}"),
                }))
            })
            .unwrap();
        let mut n = 0;
        for round in 0..30 {
            db.write(|tx| {
                for _ in 0..rng.next(40) {
                    n += 1;
                    live.push(tx.albums.insert(random_album(&mut rng, &artists, n))?);
                }
                // some leave, some change
                for _ in 0..rng.next(15) {
                    if live.is_empty() {
                        break;
                    }
                    let id = live.swap_remove(rng.next(live.len() as u64) as usize);
                    tx.albums.remove(&id)?;
                }
                for _ in 0..rng.next(15) {
                    if live.is_empty() {
                        break;
                    }
                    n += 1;
                    let id = live[rng.next(live.len() as u64) as usize];
                    tx.albums.upsert(id, random_album(&mut rng, &artists, n))?;
                }
                if round % 7 == 3 {
                    let gone = artists.swap_remove(rng.next(artists.len() as u64) as usize);
                    tx.artists.remove(&gone)?;
                }
                Ok(())
            })
            .unwrap();
            check(&db);
        }
        // numbers are given out again: the space stays as dense as its
        // high-water mark
        db.read(|r| assert!(r.docs.bound().unwrap() < 700));
    }
    let db = Catalog::open(&dir).build().unwrap();
    check(&db);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_doc_keeps_its_number_while_its_key_is_present() {
    let db = Catalog::memory().build().unwrap();
    let album = |title: &str| Album {
        title: title.into(),
        year: 1959,
        genres: vec!["jazz".into()],
        by: vec![],
    };
    let ids = db
        .write(|tx| tx.albums.insert_all([album("a"), album("b"), album("c")]))
        .unwrap();
    let docs: Vec<_> = db.read(|r| {
        ids.iter()
            .map(|id| r.docs.doc(id).unwrap().unwrap())
            .collect()
    });
    assert_eq!(
        docs.iter().map(|d| d.number()).collect::<Vec<_>>(),
        [0, 1, 2]
    );

    // a changed row keeps its doc; a removed one gives its number back
    db.write(|tx| {
        tx.albums.upsert(ids[0], album("a2"))?;
        tx.albums.remove(&ids[1])?;
        Ok(())
    })
    .unwrap();
    let d = db.write(|tx| tx.albums.insert(album("d"))).unwrap();
    db.read(|r| {
        assert_eq!(r.docs.doc(&ids[0]).unwrap(), Some(docs[0]));
        assert_eq!(r.docs.doc(&ids[1]).unwrap(), None);
        assert_eq!(r.docs.doc(&d).unwrap(), Some(docs[1]));
        assert_eq!(r.docs.key(docs[1]).unwrap(), Some(d));
        assert_eq!(r.title.get(docs[0]).unwrap().as_deref(), Some("a2"));
        assert_eq!(r.docs.bound().unwrap(), 3);
    });

    // and inside a transaction, the indexes read the writes so far
    db.write(|tx| {
        let e = tx.albums.insert(album("e"))?;
        let doc = tx.docs.doc(&e)?.expect("numbered within the transaction");
        assert!(tx.genres.get(&"jazz".to_string())?.contains(doc));
        assert_eq!(tx.year.get(doc)?, Some(1959));
        assert_eq!(
            tx.genres.top_in(1, &tx.docs.live()?)?,
            [("jazz".to_string(), 4)]
        );
        Ok(())
    })
    .unwrap();
}

// ---------------------------------------------------------------------
// The incremental paths past their thresholds: containers that change
// form, sets across two chunks, a chunk emptied, numbers given out
// again, many values ranked, and links that move.

/// A space of items, each with a list of kinds.
struct Items;

type Item = (u32, Vec<u32>);

#[derive(Schema)]
struct Pile {
    items: Table<u32, Vec<u32>>,
    #[view]
    item_docs: Docs<Items, u32, Vec<u32>>,
    #[view]
    kind: RankedSetIndex<Items, u32>,
}

impl Declare for Pile {
    fn declare(b: &mut PileBuilder) {
        b.item_docs.define(&b.items);
        b.kind
            .define(&*b.item_docs, |(_, kinds): &Item| kinds.clone());
    }
}

type PileDb = bogkit::Db<Pile>;

/// Each live doc's key, indexed by doc number, after checking the
/// numbering is a bijection onto the model's keys.
struct Numbering {
    key: Vec<Option<u32>>,
    doc: BTreeMap<u32, Doc<Items>>,
}

impl Numbering {
    fn keys(&self, set: &Bitmap<Items>) -> BTreeSet<u32> {
        set.iter()
            .map(|d| self.key[d.number() as usize].expect("a doc of a set is live"))
            .collect()
    }

    fn docs<'k>(&self, keys: impl IntoIterator<Item = &'k u32>) -> Bitmap<Items> {
        keys.into_iter().map(|k| self.doc[k]).collect()
    }
}

/// The model's sets: kind -> keys having it.
fn sets_of(model: &BTreeMap<u32, Vec<u32>>) -> BTreeMap<u32, BTreeSet<u32>> {
    let mut sets: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    for (k, kinds) in model {
        for v in kinds {
            sets.entry(*v).or_default().insert(*k);
        }
    }
    sets
}

/// The numbering of `model`'s keys, checked.
fn numbering(r: &PileRead<'_>, model: &BTreeMap<u32, Vec<u32>>) -> Numbering {
    let docs = &r.item_docs;
    let live = docs.live().unwrap();
    assert_eq!(docs.len().unwrap(), model.len() as u64);
    assert_eq!(live.len(), model.len() as u64);
    let bound = docs.bound().unwrap();
    let mut key = vec![None; bound as usize];
    let mut doc = BTreeMap::new();
    let mut keys = docs.keys().cursor();
    for d in live.iter() {
        assert!(d.number() < bound);
        let k = *keys.get(d).unwrap().expect("a live doc has its key");
        assert!(
            model.contains_key(&k),
            "doc {} names a gone key",
            d.number()
        );
        key[d.number() as usize] = Some(k);
        assert!(doc.insert(k, d).is_none(), "two docs of key {k}");
    }
    assert_eq!(doc.len(), model.len());
    for (k, d) in doc.iter().step_by(37) {
        assert_eq!(docs.doc(k).unwrap(), Some(*d));
        assert_eq!(docs.key(*d).unwrap(), Some(*k));
    }
    Numbering { key, doc }
}

/// Every read of the kind index agrees with the model, across chunks.
fn check_pile(db: &PileDb, model: &BTreeMap<u32, Vec<u32>>) -> Numbering {
    db.read(|r| {
        let n = numbering(r, model);
        let sets = sets_of(model);
        let none = BTreeSet::new();
        let want = |v: u32| sets.get(&v).unwrap_or(&none);
        let kinds: Vec<u32> = (0..4).collect();
        let got: BTreeMap<u32, Bitmap<Items>> =
            kinds.iter().map(|v| (*v, r.kind.get(v).unwrap())).collect();
        for v in &kinds {
            assert_eq!(&n.keys(&got[v]), want(*v), "kind {v}");
            assert_eq!(got[v].len(), want(*v).len() as u64);
            assert_eq!(r.kind.len(v).unwrap(), want(*v).len() as u64, "len {v}");
        }
        let values: Vec<(u32, u64)> = sets.iter().map(|(v, s)| (*v, s.len() as u64)).collect();
        assert_eq!(r.kind.values(..).unwrap(), values);
        let mut ranked = values.clone();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        assert_eq!(r.kind.top(10).unwrap(), ranked);

        // contains, on both sides of the chunk boundary and a stride
        let mut probe: BTreeSet<u32> = (0..8).chain(65_528..65_544).collect();
        probe.extend((0..n.key.len() as u32).step_by(101));
        for d in probe {
            let Some(Some(k)) = n.key.get(d as usize) else {
                continue;
            };
            let doc = n.doc[k];
            for v in &kinds {
                assert_eq!(
                    r.kind.contains(v, doc).unwrap(),
                    want(*v).contains(k),
                    "contains {v} doc {d}"
                );
            }
        }

        // counts under filters that straddle the boundary
        let live = r.item_docs.live().unwrap();
        let sevens = n.docs(model.keys().filter(|k| *k % 7 == 0));
        let high: Bitmap<Items> = live.iter().filter(|d| d.number() >= 60_000).collect();
        let upper: Bitmap<Items> = live.iter().filter(|d| d.number() >= 65_536).collect();
        for filter in [&live, &sevens, &high, &upper] {
            let fk = n.keys(filter);
            let mut counts = Vec::new();
            for v in &kinds {
                let c = want(*v).intersection(&fk).count() as u64;
                assert_eq!(r.kind.count_in(v, filter).unwrap(), c, "count_in {v}");
                if c > 0 {
                    counts.push((*v, c));
                }
            }
            assert_eq!(r.kind.counts_in(.., filter).unwrap(), counts);
            counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            assert_eq!(r.kind.top_in(4, filter).unwrap(), counts);
        }

        // set algebra across the boundary, back in keys
        let (a, b, c) = (&got[&0], &got[&1], &got[&2]);
        let (wa, wb, wc) = (want(0), want(1), want(2));
        let set = |s: std::collections::btree_set::Intersection<'_, u32>| -> BTreeSet<u32> {
            s.copied().collect()
        };
        assert_eq!(n.keys(&b.and(c)), set(wb.intersection(wc)));
        assert_eq!(n.keys(&a.and(b)), set(wa.intersection(wb)));
        assert_eq!(a.and_len(b), wa.intersection(wb).count() as u64);
        assert_eq!(
            n.keys(&b.or(c)),
            wb.union(wc).copied().collect::<BTreeSet<_>>()
        );
        assert_eq!(
            n.keys(&a.and_not(b)),
            wa.difference(wb).copied().collect::<BTreeSet<_>>()
        );
        assert_eq!(
            n.keys(&c.and_not(b)),
            wc.difference(wb).copied().collect::<BTreeSet<_>>()
        );
        assert_eq!(n.keys(&high.and(b)), set(n.keys(&high).intersection(wb)));
        assert_eq!(n.keys(&Bitmap::union([a, b, c])), {
            let mut u = wa.clone();
            u.extend(wb);
            u.extend(wc);
            u
        });

        // no container is stored empty, and each holds its chunk's docs
        r.kind
            .each_chunk(.., false, |v, hi, c| {
                assert!(!c.is_empty(), "an empty container of {v} at {hi}");
                assert_eq!(got[v].chunk(hi), Some(c));
                true
            })
            .unwrap();
        n
    })
}

/// Whether `v`'s chunk `hi` is kept as bits, or `None` without one.
fn is_bits(db: &PileDb, v: u32, hi: u16) -> Option<bool> {
    db.read(|r| {
        let set = r.kind.get(&v).unwrap();
        set.chunk(hi).map(|c| matches!(c, Container::Bits { .. }))
    })
}

fn kinds_of(k: u32) -> Vec<u32> {
    let mut kinds = vec![0];
    if k.is_multiple_of(3) {
        kinds.push(1);
    }
    if k.is_multiple_of(50) {
        kinds.push(2);
    }
    kinds
}

#[test]
fn sets_across_chunks_and_forms() {
    let db = Pile::memory().build().unwrap();
    let mut model: BTreeMap<u32, Vec<u32>> = BTreeMap::new();

    // 80_000 docs over four transactions: kind 0 every doc, 1 a third,
    // 2 a fiftieth; past 65_536 the sets span two chunks
    for batch in 0..4u32 {
        let keys = batch * 20_000..(batch + 1) * 20_000;
        db.write(|tx| {
            for k in keys.clone() {
                tx.items.upsert(k, kinds_of(k))?;
            }
            Ok(())
        })
        .unwrap();
        model.extend(keys.map(|k| (k, kinds_of(k))));
        check_pile(&db, &model);
        db.read(|r| assert_eq!(r.item_docs.bound().unwrap(), model.len() as u32));
    }
    let n = check_pile(&db, &model);
    for v in [0, 1] {
        assert_eq!(is_bits(&db, v, 0), Some(true), "kind {v} chunk 0");
        assert_eq!(is_bits(&db, v, 1), Some(true), "kind {v} chunk 1");
    }
    assert_eq!(is_bits(&db, 2, 0), Some(false));
    assert_eq!(is_bits(&db, 2, 1), Some(false));

    // chunk 1 emptied: every doc numbered past 65_535 leaves
    let upper: Vec<u32> = n
        .doc
        .iter()
        .filter(|(_, d)| d.number() >= 65_536)
        .map(|(k, _)| *k)
        .collect();
    assert_eq!(upper.len(), 80_000 - 65_536);
    db.write(|tx| {
        for k in &upper {
            assert!(tx.items.remove(k)?);
        }
        Ok(())
    })
    .unwrap();
    for k in &upper {
        model.remove(k);
    }
    check_pile(&db, &model);
    for v in 0..3 {
        assert_eq!(is_bits(&db, v, 1), None, "kind {v} chunk 1 is gone");
    }
    db.read(|r| {
        for v in 0..3u32 {
            assert_eq!(r.kind.get(&v).unwrap().containers(), 1);
        }
    });

    // kind 1 thinned within chunk 0, first to between the lines, then
    // well under: its container goes back to an array; the docs keep
    // their numbers
    for keep in [21, 45] {
        let thin: Vec<u32> = model
            .iter()
            .filter(|(k, kinds)| kinds.contains(&1) && *k % keep != 0)
            .map(|(k, _)| *k)
            .collect();
        db.write(|tx| {
            for k in &thin {
                let kinds: Vec<u32> = kinds_of(*k).into_iter().filter(|v| *v != 1).collect();
                tx.items.upsert(*k, kinds)?;
            }
            Ok(())
        })
        .unwrap();
        for k in &thin {
            model.get_mut(k).unwrap().retain(|v| *v != 1);
        }
        let again = check_pile(&db, &model);
        assert_eq!(
            again.doc,
            n.doc
                .iter()
                .filter(|(k, _)| model.contains_key(k))
                .map(|(k, d)| (*k, *d))
                .collect()
        );
    }
    let b = model.values().filter(|kinds| kinds.contains(&1)).count();
    assert!(b < 2048, "{b} left of kind 1");
    assert_eq!(is_bits(&db, 1, 0), Some(false));
    assert_eq!(is_bits(&db, 0, 0), Some(true));

    // new keys take the freed numbers first, then extend the space
    let fresh = 100_000..130_000u32;
    let freshly = |k: u32| {
        let mut kinds = vec![0];
        if k.is_multiple_of(2) {
            kinds.push(1);
        }
        if k.is_multiple_of(50) {
            kinds.push(2);
        }
        kinds
    };
    db.write(|tx| {
        for k in fresh.clone() {
            tx.items.upsert(k, freshly(k))?;
        }
        Ok(())
    })
    .unwrap();
    model.extend(fresh.clone().map(|k| (k, freshly(k))));
    let n = check_pile(&db, &model);
    db.read(|r| assert_eq!(r.item_docs.bound().unwrap(), 65_536 + 30_000));
    assert!(fresh.clone().any(|k| n.doc[&k].number() >= 65_536));
    assert!(
        fresh
            .clone()
            .any(|k| n.doc[&k].number() < 80_000 && n.doc[&k].number() >= 65_536)
    );
    for v in [0, 1] {
        assert_eq!(is_bits(&db, v, 1), Some(true), "kind {v} chunk 1 again");
    }

    // and a mixed transaction: some leave, some change, some arrive
    let mut rng = Rng(11);
    let keys: Vec<u32> = model.keys().copied().collect();
    let mut gone = BTreeSet::new();
    let mut changed = BTreeMap::new();
    for _ in 0..3_000 {
        let k = keys[rng.next(keys.len() as u64) as usize];
        if rng.next(2) == 0 {
            gone.insert(k);
            changed.remove(&k);
        } else if !gone.contains(&k) {
            let kinds: Vec<u32> = (0..4).filter(|_| rng.next(2) == 0).collect();
            changed.insert(k, kinds);
        }
    }
    let arrive: BTreeMap<u32, Vec<u32>> = (200_000..202_000).map(|k| (k, kinds_of(k))).collect();
    db.write(|tx| {
        for k in &gone {
            tx.items.remove(k)?;
        }
        for (k, kinds) in changed.iter().chain(&arrive) {
            tx.items.upsert(*k, kinds.clone())?;
        }
        Ok(())
    })
    .unwrap();
    for k in &gone {
        model.remove(k);
    }
    model.extend(changed);
    model.extend(arrive);
    check_pile(&db, &model);
    // numbers freed in a transaction are given back after its new keys
    // are numbered, so these took fresh ones
    let bound = 65_536 + 30_000 + 2_000;
    db.read(|r| assert_eq!(r.item_docs.bound().unwrap(), bound));

    // and the next transaction's new keys take exactly those
    let refill: BTreeMap<u32, Vec<u32>> = (300_000..300_000 + gone.len() as u32)
        .map(|k| (k, kinds_of(k)))
        .collect();
    db.write(|tx| {
        for (k, kinds) in &refill {
            tx.items.upsert(*k, kinds.clone())?;
        }
        Ok(())
    })
    .unwrap();
    model.extend(refill);
    check_pile(&db, &model);
    db.read(|r| {
        assert_eq!(r.item_docs.bound().unwrap(), bound);
        assert_eq!(r.item_docs.len().unwrap(), u64::from(bound));
    });
}

#[test]
fn top_in_over_many_values() {
    let db = Pile::memory().build().unwrap();
    let mut model: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut rng = Rng(5);
    // a skewed draw over 200 values, so sizes vary from hundreds to
    // a few, and many counts tie
    let draw = |rng: &mut Rng| -> Vec<u32> {
        let mut kinds = BTreeSet::new();
        for _ in 0..1 + rng.next(6) {
            let a = rng.next(200);
            let b = rng.next(200);
            kinds.insert((a * b / 200) as u32);
        }
        // and a spread, so every value has a doc or two
        kinds.insert(rng.next(200) as u32);
        kinds.into_iter().collect()
    };
    let mut next = 0u32;
    for round in 0..6 {
        db.write(|tx| {
            for _ in 0..1_500 {
                let kinds = draw(&mut rng);
                tx.items.upsert(next, kinds.clone())?;
                model.insert(next, kinds);
                next += 1;
            }
            if round > 0 {
                let keys: Vec<u32> = model.keys().copied().collect();
                for _ in 0..300 {
                    let k = keys[rng.next(keys.len() as u64) as usize];
                    if rng.next(3) == 0 {
                        tx.items.remove(&k)?;
                        model.remove(&k);
                    } else {
                        let kinds = draw(&mut rng);
                        tx.items.upsert(k, kinds.clone())?;
                        model.insert(k, kinds);
                    }
                }
            }
            Ok(())
        })
        .unwrap();
        db.read(|r| {
            let n = numbering(r, &model);
            let sets = sets_of(&model);
            assert!(sets.len() > 64, "{} values", sets.len());
            let live = r.item_docs.live().unwrap();
            let filters: Vec<Bitmap<Items>> = vec![
                live.clone(),
                n.docs(model.keys().filter(|k| *k % 3 != 0)),
                n.docs(model.keys().filter(|k| *k % 17 == 0)),
                n.docs(model.iter().filter(|(_, v)| v.len() == 1).map(|(k, _)| k)),
                Bitmap::new(),
            ];
            for f in &filters {
                let fk = n.keys(f);
                let mut want: Vec<(u32, u64)> = sets
                    .iter()
                    .map(|(v, s)| (*v, s.intersection(&fk).count() as u64))
                    .filter(|c| c.1 > 0)
                    .collect();
                assert_eq!(r.kind.counts_in(.., f).unwrap(), want);
                // most common first; among equal counts, by value
                want.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                for top in [1, 2, 10, 63, 64, 65, 100, 128, 129, 150, 199, 200, 250] {
                    assert_eq!(
                        r.kind.top_in(top, f).unwrap(),
                        want[..want.len().min(top)],
                        "top {top} of {} under a filter of {}",
                        want.len(),
                        f.len()
                    );
                }
            }
            let mut sizes: Vec<(u32, u64)> =
                sets.iter().map(|(v, s)| (*v, s.len() as u64)).collect();
            sizes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            assert_eq!(r.kind.top(500).unwrap(), sizes);
            assert_eq!(r.kind.top(70).unwrap(), sizes[..70]);
        });
    }
    // a tie at the cut: the values that place are the least of the tied
    db.read(|r| {
        let live = r.item_docs.live().unwrap();
        let mut sizes: Vec<(u32, u64)> = r.kind.values(..).unwrap();
        sizes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let cut = (65..sizes.len())
            .find(|i| sizes[*i].1 == sizes[*i - 1].1)
            .expect("some tie past the first page");
        assert_eq!(r.kind.top_in(cut, &live).unwrap(), sizes[..cut]);
    });
}

/// Two spaces and a link: each kid names its folk.
struct Kids;
struct Folks;

#[derive(Schema)]
struct Family {
    folks: Table<u32, String>,
    kids: Table<u32, u32>,
    #[view]
    folk_docs: Docs<Folks, u32, String>,
    #[view]
    kid_docs: Docs<Kids, u32, u32>,
    #[view]
    of: Link<Kids, Folks>,
}

impl Declare for Family {
    fn declare(b: &mut FamilyBuilder) {
        b.folk_docs.define(&b.folks);
        b.kid_docs.define(&b.kids);
        let pairs = b
            .kid_docs
            .entries()
            .key_by(|(_, (_, folk))| *folk)
            .map(|(doc, _)| *doc)
            .with(b.folk_docs.by_key(), |_, kid, folk| (*kid, *folk))
            .values()
            .key_by(|(kid, _)| *kid)
            .map(|(_, folk)| *folk);
        b.of.define(&pairs);
    }
}

/// `up`, `down` and both sides' lists agree with the model.
fn check_family(db: &bogkit::Db<Family>, kids: &BTreeMap<u32, u32>, folks: &BTreeSet<u32>) {
    db.read(|r| {
        assert_eq!(r.kid_docs.len().unwrap(), kids.len() as u64);
        assert_eq!(r.folk_docs.len().unwrap(), folks.len() as u64);
        let kid: BTreeMap<u32, Doc<Kids>> = kids
            .keys()
            .map(|k| (*k, r.kid_docs.doc(k).unwrap().expect("a kid has a doc")))
            .collect();
        let folk: BTreeMap<u32, Doc<Folks>> = folks
            .iter()
            .map(|f| (*f, r.folk_docs.doc(f).unwrap().expect("a folk has a doc")))
            .collect();
        // a kid of a folk that is gone has no link
        let pairs: BTreeSet<(Doc<Kids>, Doc<Folks>)> = kids
            .iter()
            .filter_map(|(k, f)| folk.get(f).map(|fd| (kid[k], *fd)))
            .collect();
        let up_of = |set: &Bitmap<Kids>| -> Bitmap<Folks> {
            pairs
                .iter()
                .filter(|(c, _)| set.contains(*c))
                .map(|(_, p)| *p)
                .collect()
        };
        let down_of = |set: &Bitmap<Folks>| -> Bitmap<Kids> {
            pairs
                .iter()
                .filter(|(_, p)| set.contains(*p))
                .map(|(c, _)| *c)
                .collect()
        };

        for (k, d) in &kid {
            let want: Vec<Doc<Folks>> = folk.get(&kids[k]).copied().into_iter().collect();
            let got = r.of.parents().get(*d).unwrap().unwrap_or_default();
            assert_eq!(got, want, "parents of kid {k}");
            let one: Bitmap<Kids> = [*d].into_iter().collect();
            assert_eq!(r.of.up(&one).unwrap(), up_of(&one), "up from kid {k}");
        }
        let mut sizes = Vec::new();
        for (f, d) in &folk {
            let want: Bitmap<Kids> = pairs.iter().filter(|p| p.1 == *d).map(|p| p.0).collect();
            assert_eq!(r.of.children().get(d).unwrap(), want, "children of {f}");
            assert_eq!(r.of.children().len(d).unwrap(), want.len());
            let one: Bitmap<Folks> = [*d].into_iter().collect();
            assert_eq!(r.of.down(&one).unwrap(), want, "down from folk {f}");
            if !want.is_empty() {
                sizes.push((*d, want.len()));
            }
        }
        // a folk with no kids left keeps no entry
        sizes.sort();
        assert_eq!(r.of.children().values(..).unwrap(), sizes);

        let all_kids = r.kid_docs.live().unwrap();
        let all_folks = r.folk_docs.live().unwrap();
        assert_eq!(r.of.up(&all_kids).unwrap(), up_of(&all_kids));
        assert_eq!(r.of.down(&all_folks).unwrap(), down_of(&all_folks));
        let odd: Bitmap<Kids> = all_kids.iter().step_by(2).collect();
        assert_eq!(r.of.up(&odd).unwrap(), up_of(&odd));
        let some: Bitmap<Folks> = all_folks.iter().step_by(2).collect();
        assert_eq!(r.of.down(&some).unwrap(), down_of(&some));
        assert!(r.of.up(&Bitmap::new()).unwrap().is_empty());
        assert!(r.of.down(&Bitmap::new()).unwrap().is_empty());
        // down then up lands within the folks started from
        let back = r.of.up(&r.of.down(&some).unwrap()).unwrap();
        assert_eq!(back.and_not(&some), Bitmap::new());
    });
}

#[test]
fn links_follow_moves_and_removals() {
    let db = Family::memory().build().unwrap();
    let mut kids: BTreeMap<u32, u32> = BTreeMap::new();
    let mut folks: BTreeSet<u32> = BTreeSet::new();
    macro_rules! step {
        (|$tx:ident| $body:block) => {{
            db.write(|$tx| {
                $body;
                Ok(())
            })
            .unwrap();
            check_family(&db, &kids, &folks);
        }};
    }
    let name = |f: u32| format!("folk {f}");

    // folks 0..=6, kids 0..30 under kid % 5: folks 5 and 6 have none
    step!(|tx| {
        for f in 0..7 {
            tx.folks.upsert(f, name(f))?;
            folks.insert(f);
        }
        for k in 0..30 {
            tx.kids.upsert(k, k % 5)?;
            kids.insert(k, k % 5);
        }
    });
    // moves: to a folk with none, and to another
    step!(|tx| {
        for (k, f) in [(3, 5), (7, 6)] {
            tx.kids.upsert(k, f)?;
            kids.insert(k, f);
        }
    });
    // folk 6's last kid leaves; folk 4's kids all move to folk 0
    step!(|tx| {
        tx.kids.remove(&7)?;
        kids.remove(&7);
        for k in [4, 9, 14, 19, 24, 29] {
            tx.kids.upsert(k, 0)?;
            kids.insert(k, 0);
        }
    });
    // a move to a folk not there; a kid moved twice in one transaction
    step!(|tx| {
        tx.kids.upsert(10, 99)?;
        kids.insert(10, 99);
        tx.kids.upsert(12, 3)?;
        tx.kids.upsert(12, 1)?;
        kids.insert(12, 1);
        // and moved away and back again: no change
        tx.kids.upsert(13, 2)?;
        tx.kids.upsert(13, 3)?;
    });
    // the missing folk arrives; folk 0 leaves with its kids in place
    step!(|tx| {
        tx.folks.upsert(99, name(99))?;
        folks.insert(99);
        tx.folks.remove(&0)?;
        folks.remove(&0);
    });
    // a new folk, likely on folk 0's old number, takes one of its
    // kids and a new one
    step!(|tx| {
        tx.folks.upsert(77, name(77))?;
        folks.insert(77);
        tx.kids.upsert(0, 77)?;
        kids.insert(0, 77);
        tx.kids.upsert(100, 77)?;
        kids.insert(100, 77);
    });
    // both of folk 77's kids leave; folk 5's only kid moves away
    step!(|tx| {
        tx.kids.remove(&0)?;
        kids.remove(&0);
        tx.kids.remove(&100)?;
        kids.remove(&100);
        tx.kids.upsert(3, 6)?;
        kids.insert(3, 6);
    });
    // folk 0 returns: the kids still naming it link again
    step!(|tx| {
        tx.folks.upsert(0, name(0))?;
        folks.insert(0);
    });
}
