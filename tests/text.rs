//! A text index over a doc space: term, prefix and boolean matches,
//! posting cursors, ranking under a filter and BM25 scorers, against
//! brute force over the table indexed.

use std::collections::BTreeMap;

use bogkit::{
    Codec, Declare, Id, Schema, Table,
    search::{
        AndAll, Bitmap, Bm25, Doc, DocSet, Docs, DocsRead, RangeIndex, SetIndexRead, Simple,
        TextIndex, TextRead, Tokenizer, top_scored,
    },
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Codec)]
struct Album {
    title: String,
    year: u32,
}

/// The doc space.
struct Albums;

#[derive(Schema)]
struct Shelf {
    albums: Table<Id<Album>, Album>,
    #[view]
    docs: Docs<Albums, Id<Album>, Album>,
    #[view]
    text: TextIndex<Albums>,
    #[view]
    years: RangeIndex<Albums, u32>,
}

impl Declare for Shelf {
    fn declare(b: &mut ShelfBuilder) {
        b.docs.define(&b.albums);
        b.text
            .define(&*b.docs, |(_, a): &(Id<Album>, Album)| a.title.clone());
        b.years
            .define(&*b.docs, |(_, a): &(Id<Album>, Album)| [a.year]);
    }
}

type Model = BTreeMap<Id<Album>, Album>;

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

const WORDS: [&str; 10] = [
    "alpha", "alto", "beta", "bebop", "gamma", "delta", "dub", "eps", "zeta", "theta",
];

const QUERIES: [&str; 7] = [
    "alpha",
    "theta",
    "alpha theta",
    "Beta gamma delta",
    "eps zeta dub theta alpha",
    "nope",
    "",
];

fn album(rng: &mut Rng) -> Album {
    let len = 1 + rng.next(30);
    let words: Vec<&str> = (0..len)
        .map(|_| {
            // skewed: alpha is very common, theta rare
            let u = rng.next(1000) as f64 / 1000.0;
            WORDS[(u * u * u * WORDS.len() as f64) as usize]
        })
        .collect();
    Album {
        title: words.join(" "),
        year: 1950 + rng.next(40) as u32,
    }
}

/// Rankings agree: the same length, each place's score within `eps` of
/// the brute force's, and each doc truly scoring that. Equal scores may
/// sum in another order, so ties are not held to doc order here.
fn same_ranking(got: &[(Doc<Albums>, f64)], want: &[(Doc<Albums>, f64)], eps: f64, what: &str) {
    let truth: BTreeMap<Doc<Albums>, f64> = want.iter().copied().collect();
    assert_eq!(got.len(), want.len(), "{what}");
    let mut seen = std::collections::BTreeSet::new();
    for ((gd, gs), (_, ws)) in got.iter().zip(want) {
        assert!(seen.insert(*gd), "{what}: {gd:?} twice");
        let tol = eps * ws.abs().max(1.0);
        assert!((gs - ws).abs() < tol, "{what}: {gs} vs {ws}");
        let t = truth.get(gd).copied().unwrap_or(f64::NAN);
        assert!((t - ws).abs() < tol, "{what}: {gd:?} scores {t}, not {ws}");
    }
}

/// Every read of the text index agrees with `model`.
fn check(
    model: &Model,
    docs: &DocsRead<'_, Albums, Id<Album>>,
    text: &TextRead<'_, Albums>,
    years: &SetIndexRead<'_, Albums, u32>,
) {
    let mut of: BTreeMap<Doc<Albums>, Vec<String>> = BTreeMap::new();
    for (id, a) in model {
        let doc = docs.doc(id).unwrap().expect("a present key has a doc");
        of.insert(doc, Simple::tokenize(&a.title));
    }
    assert_eq!(text.len().unwrap(), model.len());
    let set = |f: &dyn Fn(&[String]) -> bool| -> Bitmap<Albums> {
        of.iter().filter(|(_, t)| f(t)).map(|(d, _)| *d).collect()
    };
    for (d, t) in &of {
        assert_eq!(text.doc_len(*d).unwrap(), t.len());
    }
    let sixties = years.range(1960..1970).unwrap();

    // terms, and their postings as a doc set
    for w in WORDS.iter().chain(&["nope"]) {
        let want = set(&|t| t.iter().any(|x| x == w));
        assert_eq!(text.term(w).unwrap(), want, "term {w}");
        assert_eq!(text.doc_frequency(w).unwrap() as u64, want.len());
        let postings: Vec<(Doc<Albums>, usize)> = of
            .iter()
            .map(|(d, t)| (*d, t.iter().filter(|x| x == w).count()))
            .filter(|p| p.1 > 0)
            .collect();
        assert_eq!(text.postings(w).unwrap(), postings, "postings {w}");

        let cursor = || text.cursor(w).unwrap();
        assert_eq!(cursor().estimate(), want.len());
        assert_eq!(cursor().to_bitmap().unwrap(), want);
        assert_eq!(
            cursor().and(&sixties).to_bitmap().unwrap(),
            want.and(&sixties)
        );
        assert_eq!(
            sixties.docs().and_not(cursor()).to_bitmap().unwrap(),
            sixties.and_not(&want)
        );
        assert_eq!(
            cursor().or(&sixties).to_bitmap().unwrap(),
            want.or(&sixties)
        );
    }

    // prefixes
    for p in ["a", "al", "b", "be", "d", "z", "q", ""] {
        let want = set(&|t| t.iter().any(|x| x.starts_with(p)));
        assert_eq!(text.prefix(p).unwrap(), want, "prefix {p}");
    }

    // boolean matches, by bitmap and by intersecting cursors
    for q in QUERIES {
        let terms = Simple::tokenize(q);
        let all = set(&|t| !terms.is_empty() && terms.iter().all(|w| t.contains(w)));
        let any = set(&|t| terms.iter().any(|w| t.contains(w)));
        assert_eq!(text.matching(q).unwrap(), all, "matching {q}");
        assert_eq!(text.matching_any(q).unwrap(), any, "matching_any {q}");
        if !terms.is_empty() {
            let sets: Vec<Box<dyn DocSet<Albums>>> = terms
                .iter()
                .map(|w| Box::new(text.cursor(w).unwrap()) as Box<dyn DocSet<Albums>>)
                .collect();
            assert_eq!(AndAll::new(sets).to_bitmap().unwrap(), all, "cursors {q}");
        }
    }

    // ranking, whole and under filters, against brute-force BM25
    if of.is_empty() {
        return;
    }
    let n = of.len() as f64;
    let avg = of.values().map(Vec::len).sum::<usize>() as f64 / n;
    let p = Bm25::default();
    let mut df: BTreeMap<&str, f64> = BTreeMap::new();
    for t in of.values() {
        let mut seen: Vec<&str> = t.iter().map(String::as_str).collect();
        seen.sort_unstable();
        seen.dedup();
        for w in seen {
            *df.entry(w).or_insert(0.0) += 1.0;
        }
    }
    let brute = |q: &str, within: &Bitmap<Albums>| -> Vec<(Doc<Albums>, f64)> {
        let mut terms = Simple::tokenize(q);
        terms.sort();
        terms.dedup();
        let mut out = Vec::new();
        for (d, t) in &of {
            if !within.contains(*d) {
                continue;
            }
            let (mut s, mut hit) = (0.0, false);
            for w in &terms {
                let tf = t.iter().filter(|x| *x == w).count() as f64;
                if tf == 0.0 {
                    continue;
                }
                hit = true;
                let df = df[w.as_str()];
                let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                let norm = p.k1 * (1.0 - p.b + p.b * t.len() as f64 / avg);
                s += idf * (tf * (p.k1 + 1.0)) / (tf + norm);
            }
            if hit {
                out.push((*d, s));
            }
        }
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out
    };
    let live = docs.live().unwrap();
    let sparse: Bitmap<Albums> = live.iter().step_by(7).collect();
    let filters = [
        ("live", live.clone()),
        ("sixties", sixties.clone()),
        ("sparse", sparse),
        ("none", Bitmap::new()),
    ];
    for q in QUERIES {
        for (name, within) in &filters {
            let all = brute(q, within);
            for k in [1, 3, 10, 50, 1000] {
                let want = &all[..all.len().min(k)];
                let what = format!("{q:?} in {name}, k={k}");
                same_ranking(&text.search_in(q, k, within).unwrap(), want, 1e-9, &what);
                if *name == "live" {
                    same_ranking(&text.search(q, k).unwrap(), want, 1e-9, &what);
                }
                // the generic top-k over a scorer, in f32
                let scored: Vec<(Doc<Albums>, f64)> =
                    top_scored(within, text.scorer(q, p).unwrap(), k)
                        .unwrap()
                        .into_iter()
                        .map(|(d, s)| (d, f64::from(s)))
                        .collect();
                // docs of the filter without a term score nothing
                let scored: Vec<_> = scored.into_iter().filter(|s| s.1 > 0.0).collect();
                same_ranking(&scored, want, 1e-5, &format!("{what}: scorer"));
            }
        }
    }
}

#[test]
fn text_index_agrees_with_brute_force() {
    let dir = std::env::temp_dir().join(format!("bogkit-text-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut rng = Rng(11);
    let mut model = Model::new();
    {
        let db = Shelf::open(&dir).build().unwrap();
        // one large commit, checkpointed, then small ones: changes land
        // in younger runs than the rows they touch
        let ids = db
            .write(|tx| tx.albums.insert_all((0..1500).map(|_| album(&mut rng))))
            .unwrap();
        db.read(|r| {
            for id in &ids {
                model.insert(*id, r.albums.get(id).unwrap().unwrap());
            }
        });
        db.checkpoint().unwrap();
        db.read(|r| check(&model, &r.docs, &r.text, &r.years));
        for round in 0..6 {
            db.write(|tx| {
                for _ in 0..40 {
                    let keys: Vec<Id<Album>> = model.keys().copied().collect();
                    let id = keys[rng.next(keys.len() as u64) as usize];
                    match rng.next(4) {
                        0 => {
                            tx.albums.remove(&id)?;
                            model.remove(&id);
                        }
                        1 => {
                            let a = album(&mut rng);
                            model.insert(tx.albums.insert(a.clone())?, a);
                        }
                        _ => {
                            let a = album(&mut rng);
                            tx.albums.upsert(id, a.clone())?;
                            model.insert(id, a);
                        }
                    }
                }
                // inside the transaction, every read sees its writes
                if round == 2 {
                    check(&model, &tx.docs, &tx.text, &tx.years);
                }
                Ok(())
            })
            .unwrap();
            db.read(|r| check(&model, &r.docs, &r.text, &r.years));
        }
    }
    // and after recovery
    let db = Shelf::open(&dir).build().unwrap();
    db.read(|r| check(&model, &r.docs, &r.text, &r.years));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn retraction_follows_reused_numbers() {
    let db = Shelf::memory().build().unwrap();
    let at = |title: &str| Album {
        title: title.into(),
        year: 1959,
    };
    let ids = db
        .write(|tx| {
            tx.albums
                .insert_all([at("Blue Train"), at("Kind of Blue"), at("Giant Steps")])
        })
        .unwrap();
    let kind = db.read(|r| r.docs.doc(&ids[1]).unwrap().unwrap());

    // retitle one, remove another; then a new album takes its number
    db.write(|tx| {
        tx.albums.upsert(ids[0], at("Lush Life"))?;
        tx.albums.remove(&ids[1]).map(|_| ())
    })
    .unwrap();
    let moon = db.write(|tx| tx.albums.insert(at("Blue Moon"))).unwrap();
    db.read(|r| {
        assert_eq!(r.docs.doc(&moon).unwrap(), Some(kind));
        let t = &r.text;
        assert_eq!(t.len().unwrap(), 3);
        assert_eq!(t.term("blue").unwrap(), [kind].into_iter().collect());
        assert!(t.term("kind").unwrap().is_empty());
        assert!(t.term("train").unwrap().is_empty());
        assert_eq!(t.doc_len(kind).unwrap(), 2);
        assert_eq!(t.postings("blue").unwrap(), [(kind, 1)]);
        let lush = r.docs.doc(&ids[0]).unwrap().unwrap();
        assert_eq!(
            t.matching("life lush").unwrap(),
            [lush].into_iter().collect()
        );
        let hits = t.search("blue", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, kind);
        assert_eq!(t.complete("b", 5).unwrap(), [("blue".to_string(), 1)]);
    });

    // inside a transaction: the new doc is searchable before commit,
    // and a scorer reads alongside a posting cursor
    db.write(|tx| {
        let id = tx.albums.insert(at("Blue in Green"))?;
        let doc = tx.docs.doc(&id)?.expect("numbered");
        assert!(tx.text.term("green")?.contains(doc));
        let blue = tx.text.cursor("blue")?;
        let top = top_scored(blue, tx.text.scorer("blue green", Bm25::default())?, 1)?;
        assert_eq!(top[0].0, doc);
        let within: Bitmap<Albums> = [doc].into_iter().collect();
        assert_eq!(tx.text.search_in("blue", 5, &within)?.len(), 1);
        Ok(())
    })
    .unwrap();
}
