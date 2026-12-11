//! Declaring keyspaces and opening a store.

use super::*;

pub struct StoreBuilder {
    pub(super) durability_policy: DurabilityPolicy,
    pub(super) dir: Option<PathBuf>,
    pub(super) keyspaces: Map<u64, KeyspaceDecl>,
    pub(super) opts: StoreOptions,
    pub(super) graph: u64,
    pub(super) adopt_layouts: bool,
    pub(super) keep_unregistered: bool,
}

impl StoreBuilder {
    /// An in-memory store unless [`dir`](Self::dir) is set. Policies that
    /// write need a directory.
    pub fn new(durability_policy: DurabilityPolicy) -> Self {
        StoreBuilder {
            durability_policy,
            dir: None,
            keyspaces: Map::default(),
            opts: StoreOptions::default(),
            graph: 0,
            adopt_layouts: false,
            keep_unregistered: false,
        }
    }

    /// Fail with [`Error::UnknownKeyspace`] where the store holds a base
    /// keyspace that is not registered, instead of dropping it.
    ///
    /// By default opening a store makes it hold what is registered: a
    /// keyspace no longer registered is emptied and forgotten, which is
    /// how a table is removed from a schema. That cannot be undone, and
    /// a keyspace left out by mistake goes the same way; set this where
    /// that matters more than the convenience. A keyspace is known by
    /// its id, which a schema makes from its field's name: a renamed
    /// table is a new, empty one, and the old one is dropped.
    pub fn keep_unregistered(mut self) -> Self {
        self.keep_unregistered = true;
        self
    }

    /// Open even where a keyspace's registered [layout](codec::Layout)
    /// differs from the one it was written with, and record the
    /// registered one, instead of failing with
    /// [`Error::KeyspaceLayout`].
    ///
    /// For a change the stored bytes still decode under, which the
    /// layout cannot tell from one they do not: a variant appended to an
    /// enum, or a hand-written codec that reads both its old and new
    /// forms. Nothing is checked, for any keyspace: rows written under a
    /// layout they do not decode as fail, or decode as something else,
    /// when they are read. Open once with it and take it out again.
    pub fn adopt_layouts(mut self) -> Self {
        self.adopt_layouts = true;
        self
    }

    /// Replace every size limit at once.
    pub fn options(mut self, opts: StoreOptions) -> Self {
        self.opts = opts;
        self
    }

    /// Adjust the size limits in place.
    pub fn options_with(mut self, f: impl FnOnce(&mut StoreOptions)) -> Self {
        f(&mut self.opts);
        self
    }

    /// Checkpoint once the WAL reaches this many bytes. Defaults to 64 MiB.
    pub fn wal_limit(mut self, bytes: u64) -> Self {
        self.opts.wal_limit = bytes;
        self
    }

    /// Checkpoint once committed data in memory reaches this many bytes.
    /// Defaults to 64 MiB.
    pub fn memtable_limit(mut self, bytes: usize) -> Self {
        self.opts.memtable_limit = bytes;
        self
    }

    /// Kill a write tx once its writes hold this many bytes. Defaults to
    /// 64 MiB.
    pub fn tx_memory_limit(mut self, bytes: usize) -> Self {
        self.opts.tx_memory_limit = bytes;
        self
    }

    /// Target size of a checkpoint table's blocks. Defaults to 4 KiB.
    pub fn block_size(mut self, bytes: usize) -> Self {
        self.opts.block_size = bytes;
        self
    }

    /// Bytes of decoded values to keep for
    /// [shared reads](crate::store::Snapshot::get_shared). Defaults to
    /// 32 MiB; zero keeps none.
    pub fn row_cache_size(mut self, bytes: usize) -> Self {
        self.opts.row_cache_size = bytes;
        self
    }

    /// Bytes of checkpoint blocks to keep in memory. Defaults to 32 MiB.
    pub fn cache_size(mut self, bytes: usize) -> Self {
        self.opts.cache_size = bytes;
        self
    }

    /// Bytes of tables to read in place from mappings of their files; see
    /// [`StoreOptions::map_size`]. Defaults to 256 MiB.
    pub fn map_size(mut self, bytes: usize) -> Self {
        self.opts.map_size = bytes;
        self
    }

    /// Size the store's memory limits from one number; see
    /// [`StoreOptions::resolved`]. No budget by default.
    pub fn memory_budget(mut self, bytes: usize) -> Self {
        self.opts.memory_budget = Some(bytes);
        self
    }

    /// The size limits as the store will use them.
    pub fn resolved_options(&self) -> StoreOptions {
        self.opts.resolved()
    }

    /// Replace the durability policy.
    pub fn durability(mut self, policy: DurabilityPolicy) -> Self {
        self.durability_policy = policy;
        self
    }

    /// Keep the store in `dir`, creating it if needed.
    pub fn dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.dir = Some(dir.into());
        self
    }

    /// Declare a base keyspace, one the application writes. Every keyspace
    /// a transaction opens must be declared, and every keyspace in the WAL
    /// must be declared with the types it was written with.
    pub fn keyspace<K, M>(self, id: KeyspaceId<K, M>) -> Self
    where
        K: OrderedCodec + Clone + Send + Sync + 'static,
        M: Merge,
        M::Value: Codec + Sync,
    {
        self.declare(id, false)
    }

    /// Declare a derived keyspace, one the graph computes from base
    /// keyspaces. When the store opens under a different
    /// [`graph`](Self::graph) fingerprint, or with different derived
    /// keyspaces, than it last recorded, every derived keyspace is
    /// truncated and rebuilt; see [`build_with`](Self::build_with).
    ///
    /// A derived keyspace that is no longer declared is dropped, whether
    /// or not [`keep_unregistered`](Self::keep_unregistered) is set.
    pub fn derived<K, M>(self, id: KeyspaceId<K, M>) -> Self
    where
        K: OrderedCodec + Clone + Send + Sync + 'static,
        M: Merge,
        M::Value: Codec + Sync,
    {
        self.declare(id, true)
    }

    /// The fingerprint of the graph that computes the derived keyspaces,
    /// typically [`OpDag::fingerprint`](crate::dataflow::graph::OpDag::fingerprint)
    /// mixed with a schema version.
    pub fn graph(mut self, fingerprint: u64) -> Self {
        self.graph = fingerprint;
        self
    }

    pub(super) fn declare<K, M>(mut self, id: KeyspaceId<K, M>, derived: bool) -> Self
    where
        K: OrderedCodec + Clone + Send + Sync + 'static,
        M: Merge,
        M::Value: Codec + Sync,
    {
        let decl = KeyspaceDecl {
            key: type_name::<K>(),
            merge: type_name::<M>(),
            layout: keyspace_layout::<K, M>(),
            derived,
            replay: replay_section::<K, M>,
            write_run: write_run::<K, M>,
            measure: measure_tree::<K, M::Value>,
            fold: fold_trees::<K, M>,
            fold_into: fold_into::<K, M>,
            add_encoded: M::ADDITIVE.then_some(add_encoded::<M>),
            group_prefix: K::group_prefix,
            compressed: false,
            indexes: Vec::new(),
        };
        if let Some(prev) = self.keyspaces.get(&id.raw()) {
            assert!(
                (prev.key, prev.merge, prev.derived) == (decl.key, decl.merge, decl.derived),
                "keyspace {} declared twice differently",
                id.raw()
            );
            return self;
        }
        self.keyspaces.insert(id.raw(), decl);
        self
    }

    /// Compress keyspace `id`, which must already be declared, in the
    /// tables written from now on: each block with LZ4, where that makes
    /// it at least an eighth smaller. Tables already written stay as
    /// they are until compaction rewrites them, and either kind is read
    /// whatever is asked for here.
    ///
    /// This suits a keyspace that is large and seldom read, or whose
    /// values compress well. A compressed block is decompressed when it
    /// is read into the cache and cannot be served from a
    /// [mapping](Self::map_size), so reads that miss the cache cost more
    /// and the fastest read path is given up.
    pub fn compressed<K, M: Merge>(mut self, id: KeyspaceId<K, M>) -> Self {
        self.keyspaces
            .get_mut(&id.raw())
            .unwrap_or_else(|| panic!("keyspace {} compressed before it is declared", id.raw()))
            .compressed = true;
        self
    }

    /// Keep a run index of type `I` on every run of keyspace `id`, which
    /// must already be declared. See [`RunIndex`].
    pub fn indexed<K, M, I>(mut self, id: KeyspaceId<K, M>) -> Self
    where
        K: OrderedCodec + Clone + Send + Sync + 'static,
        M: Merge,
        M::Value: Codec + Sync,
        I: RunIndex<K, M::Value>,
    {
        let decl = self
            .keyspaces
            .get_mut(&id.raw())
            .unwrap_or_else(|| panic!("keyspace {} indexed before it is declared", id.raw()));
        assert_eq!(
            (decl.key, decl.merge),
            (type_name::<K>(), type_name::<M>()),
            "keyspace {} indexed with other types than declared",
            id.raw()
        );
        let kind = IndexKind::of::<K, M, I>();
        assert!(
            decl.indexes
                .iter()
                .all(|k| k.id != kind.id && k.name != kind.name),
            "index {} registered twice on keyspace {}",
            kind.name,
            id.raw()
        );
        decl.indexes.push(kind);
        self
    }

    /// Open the store. Fails with [`Error::RebuildRequired`] if derived
    /// state must be rebuilt; use [`build_with`](Self::build_with) then.
    pub fn build(self) -> Result<Store> {
        self.open(None)
    }

    /// Open the store, rebuilding derived state with `replay` if the graph
    /// fingerprint or the set of derived keyspaces changed since the last
    /// open recorded them.
    ///
    /// A rebuild truncates every derived keyspace, then commits write
    /// transactions until `replay` returns `false`. Each call gets a fresh
    /// tx and should feed the graph a chunk of the base keyspaces, read
    /// through the tx, as inserts, and run it; chunking keeps each tx
    /// within the tx memory limit. Chunks commit as they go, but the store
    /// is not handed out until the last, so nobody sees a partial rebuild.
    /// Each tx reports [`WriteTx::rebuilding`], and [`Check`](crate::ops::Check)
    /// accepts everything in one: a chunk can hold a state the rows never
    /// passed through, such as a sum with only its negative rows so far.
    /// The rows were checked when first written; a check added since is
    /// enforced only on later writes.
    ///
    /// If `replay` or a commit fails, open fails, and the next open starts
    /// the rebuild over.
    pub fn build_with(
        self,
        mut replay: impl FnMut(&mut WriteTx<'_>) -> Result<bool>,
    ) -> Result<Store> {
        self.open(Some(&mut replay))
    }

    pub(super) fn open(self, rebuild: Option<&mut Replay<'_>>) -> Result<Store> {
        let StoreBuilder {
            durability_policy: dp,
            dir,
            keyspaces,
            opts,
            graph,
            adopt_layouts,
            keep_unregistered,
        } = self;
        dp.validate().map_err(Error::Policy)?;
        let opts = opts.resolved();
        opts.validate()?;

        // the fingerprint covers which keyspaces are derived, and as what
        let mut fp = Fingerprint::new();
        fp.write_u64(graph);
        let mut derived: Vec<(&u64, &KeyspaceDecl)> =
            keyspaces.iter().filter(|(_, d)| d.derived).collect();
        derived.sort_unstable_by_key(|(id, _)| **id);
        for (id, d) in derived {
            fp.write_u64(*id);
            fp.write_u64(d.layout);
        }
        let fp = fp.finish();

        let Some(dir) = dir else {
            if !matches!(dp.write, Never) {
                return Err(Error::Policy("writing a WAL needs a directory"));
            }
            let mut m = Manifest::new(dp);
            m.graph = Some(fp);
            let writer = StoreWriter::new(None, m, None, dp);
            return Ok(Store::new(
                Replayed::default(),
                Vec::new(),
                writer,
                keyspaces,
                opts,
                0,
                None,
            ));
        };

        fs::create_dir_all(&dir).ctx("creating", &dir)?;
        let lock_path = dir.join("LOCK");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .ctx("opening", &lock_path)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::Locked(dir)),
            Err(TryLockError::Error(e)) => return Err(e).ctx("locking", &lock_path),
        }

        // replay whatever is on disk even if this run will not write: the
        // previous run's settings may have differed from these
        let mut m = match manifest::read(&dir).ctx("reading manifest in", &dir)? {
            Some(text) => {
                match Manifest::format_of(&text).map_err(Error::Manifest)? {
                    FORMAT => {}
                    found => {
                        return Err(Error::Format {
                            found,
                            supported: FORMAT,
                        });
                    }
                }
                Manifest::parse(&text).map_err(Error::Manifest)?
            }
            None => Manifest::new(dp),
        };
        // a changed graph empties every derived keyspace before anything
        // reads it (see `reconcile_graph`), so what they were written as
        // does not matter: their layouts are not held to, and their WAL
        // sections are not decoded
        let rebuilt: BTreeSet<u64> = match m.graph == Some(fp) {
            true => BTreeSet::new(),
            false => keyspaces
                .iter()
                .filter(|(_, d)| d.derived)
                .map(|(id, _)| *id)
                .collect(),
        };
        for (id, decl) in &keyspaces {
            let Some((key, merge)) = m.keyspaces.get(id) else {
                continue;
            };
            if rebuilt.contains(id) {
                continue;
            }
            let recorded = (key.clone(), merge.clone());
            let registered = (decl.key, decl.merge);
            match m.layouts.get(id) {
                Some(layout) if *layout == decl.layout || adopt_layouts => {}
                Some(_) => {
                    return Err(Error::KeyspaceLayout {
                        id: *id,
                        recorded,
                        registered,
                    });
                }
                // written before layouts were recorded: the type names
                // are all there is to hold it to, and its layout is
                // recorded from here on
                None if (key.as_str(), merge.as_str()) == registered => {}
                None => {
                    return Err(Error::KeyspaceType {
                        id: *id,
                        recorded,
                        registered,
                    });
                }
            }
        }
        // keyspaces nobody registers any more; their data is ignored
        // until they are truncated. A derived one always goes: it is the
        // graph's to keep or not. A base one goes unless that was refused,
        // and is then an error where a table or the WAL still holds it.
        let dropped: BTreeSet<u64> = m
            .keyspaces
            .keys()
            .copied()
            .filter(|id| !keyspaces.contains_key(id))
            .filter(|id| !keep_unregistered || m.derived.contains(id))
            .collect();
        sweep_orphans(&dir, &m)?;
        let tables = open_tables(&dir, &m, &keyspaces, &dropped)?;
        let unread: BTreeSet<u64> = dropped.union(&rebuilt).copied().collect();
        let replayed = replay(&dir, &m, &keyspaces, &unread)?;

        // appending after a torn tail would hide every later frame from
        // replay, so seal the segment at its last good frame instead
        if let Some(valid) = replayed.torn_active {
            m.segments.last_mut().expect("torn segment exists").sealed = Some(valid);
        }
        let wal = if matches!(dp.write, Never) {
            None
        } else {
            Some(match m.active() {
                Some(seg) => {
                    let path = dir.join(seg.file_name());
                    let file = OpenOptions::new()
                        .append(true)
                        .open(&path)
                        .ctx("opening WAL", &path)?;
                    let size = file.metadata().ctx("opening WAL", &path)?.len() as usize;
                    Wal {
                        path,
                        file,
                        #[cfg(test)]
                        fail_next_write: false,
                        buffer: Vec::new(),
                        size,
                    }
                }
                None => new_segment(&dir, &mut m)?,
            })
        };

        // what the next open would replay, which drives auto-checkpoints
        let mut wal_bytes = 0;
        for seg in &m.segments {
            let path = dir.join(seg.file_name());
            let len = match seg.sealed {
                Some(len) => len,
                None => fs::metadata(&path).ctx("reading", &path)?.len(),
            };
            // frames only: the header is not replayed
            wal_bytes += len.saturating_sub(WAL_MAGIC.len() as u64);
        }

        m.policy = dp;
        m.options = opts.named();
        // dropped keyspaces stay listed until truncated, so a crash before
        // then still knows to ignore them
        m.keyspaces.retain(|id, _| dropped.contains(id));
        m.keyspaces.extend(
            keyspaces
                .iter()
                .map(|(id, d)| (*id, (d.key.to_string(), d.merge.to_string()))),
        );
        m.layouts.retain(|id, _| dropped.contains(id));
        m.layouts
            .extend(keyspaces.iter().map(|(id, d)| (*id, d.layout)));
        let dropped_derived = dropped.iter().copied().filter(|id| m.derived.contains(id));
        m.derived = keyspaces
            .iter()
            .filter(|(_, d)| d.derived)
            .map(|(id, _)| *id)
            .chain(dropped_derived)
            .collect();
        manifest::stage(&dir, &m).ctx("writing manifest in", &dir)?;
        manifest::install(&dir).map_err(|e| match e {
            InstallError::Unchanged(e) | InstallError::Uncertain(e) => {
                Error::io(format!("installing manifest in {}", dir.display()), e)
            }
        })?;

        let writer = StoreWriter::new(Some(dir), m, wal, dp);
        let store = Store::new(
            replayed,
            tables,
            writer,
            keyspaces,
            opts,
            wal_bytes,
            Some(lock),
        );
        // the previous run may have left too much WAL, memtable, or tables
        if store.maintenance_due() {
            store.request_maintenance();
        }
        store.reconcile_graph(fp, &dropped, rebuild)?;
        Ok(store)
    }
}

/// Feeds one chunk of base state to the graph; see
/// [`StoreBuilder::build_with`].
pub(super) type Replay<'r> = dyn FnMut(&mut WriteTx<'_>) -> Result<bool> + 'r;
