//! Snapshots: reads of one committed version, across layers and tables.

use super::{Arc, Version, Store, OrderedCodec, Merge, Codec, KeyspaceId, Result, Cow, Resident, Trust, Error, Any, Write, Deref, RangeBounds, IoContext, ResidentSize, EncodedBuilder, RunIndex, Publish, Row, Cursor, IndexedRun, type_name, Run, PhantomData, table_index, OverlayRun, Bound, TxState, empty_bounds, Source, TableCursor, DecodeError};

pub struct Snapshot<'s> {
    pub(super) version: Arc<Version>,
    pub(super) store: &'s Store,
}
impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        let mut map = self.store.snapshots();
        match map.get_mut(&self.version.epoch) {
            Some(n) if *n > 1 => *n -= 1,
            Some(_) => {
                map.remove(&self.version.epoch);
            }
            None => unreachable!("snapshot epoch missing from map"),
        }
    }
}
impl<'s> Snapshot<'s> {
    /// The newest epoch this snapshot can see.
    pub fn epoch(&self) -> u64 {
        self.version.epoch
    }

    pub fn store(&self) -> &'s Store {
        self.store
    }

    /// The newest committed value of `key`: the first layer, newest first,
    /// that mentions the key decides, then the first table, newest first.
    /// A tombstone there means absent.
    pub fn get<K, M>(
        &self,
        keyspace: KeyspaceId<K, M>,
        key: &K,
    ) -> Result<Option<Cow<'_, M::Value>>>
    where
        K: OrderedCodec + 'static,
        M: Merge,
        M::Value: Codec,
    {
        let ks = keyspace.raw();
        let mut hits = self
            .version
            .layers
            .iter()
            .rev()
            .filter_map(|layer| layer.trees.get(&ks))
            .map(|t| {
                t.tree
                    .downcast_ref::<Resident<K, M::Value>>()
                    .expect("keyspace id reused with a different type")
            })
            .filter_map(|tree| tree.get(key));
        // an additive keyspace's value is the sum of every source's
        let mut sum: Option<Cow<'_, M::Value>> = None;
        if M::ADDITIVE {
            for amount in hits.flatten() {
                add_amount::<M>(&mut sum, Cow::Borrowed(amount));
            }
        } else if let Some(slot) = hits.next() {
            return Ok(slot.as_ref().map(Cow::Borrowed));
        }
        let mut tables = self.version.tables_for(ks).peekable();
        if tables.peek().is_some() {
            let mut probe = Vec::with_capacity(key.encode_ordered_size());
            key.encode_ordered(&mut probe);
            for table in tables {
                if let Some((block, range)) = table.get(ks, &probe, &self.store.cache)? {
                    let value = range
                        .map(|r| M::decode_stored(&block[r], Trust::TABLE))
                        .transpose()
                        .map_err(|e| {
                            Error::corrupt(table.path(), 0, format!("keyspace {ks}: {e}"))
                        })?;
                    if !M::ADDITIVE {
                        return Ok(value.map(Cow::Owned));
                    }
                    if let Some(amount) = value {
                        add_amount::<M>(&mut sum, Cow::Owned(amount));
                    }
                }
            }
        }
        Ok(sum.filter(|s| !M::consider_delete(s)))
    }

    /// [`get`](Self::get), sharing the value with other readers where
    /// that saves decoding it. A value read from a table is decoded once
    /// and kept, within the store's
    /// [`row_cache_size`](crate::store::StoreOptions::row_cache_size),
    /// for as long as it goes on being read; every reader of it gets the
    /// same allocation. This is for wide values read often and only
    /// looked at.
    ///
    /// A value still in memory is cloned, and so is the sum an additive
    /// keyspace makes, since neither is worth keeping twice.
    pub fn get_shared<K, M>(
        &self,
        keyspace: KeyspaceId<K, M>,
        key: &K,
    ) -> Result<Option<Arc<M::Value>>>
    where
        K: OrderedCodec + 'static,
        M: Merge,
        M::Value: Codec + Send + Sync + 'static,
    {
        let row = self.shared_row(keyspace, key, 0, |v| Some(Arc::new(v.into_owned()) as Row))?;
        Ok(row.map(|row| {
            row.downcast::<M::Value>()
                .expect("keyspace id reused with a different type")
        }))
    }

    /// [`get_shared`](Self::get_shared) of what `make` makes of the
    /// value, kept under `lens`: a number, not zero, that stands for
    /// `make` and for nothing else in this store. Nothing is kept of a
    /// value `make` turns down.
    pub fn get_through<K, M>(
        &self,
        keyspace: KeyspaceId<K, M>,
        key: &K,
        lens: u32,
        make: &dyn Fn(&M::Value) -> Option<Row>,
    ) -> Result<Option<Row>>
    where
        K: OrderedCodec + 'static,
        M: Merge,
        M::Value: Codec + Send + Sync + 'static,
    {
        self.shared_row(keyspace, key, lens, |v| make(&v))
    }

    fn shared_row<K, M>(
        &self,
        keyspace: KeyspaceId<K, M>,
        key: &K,
        lens: u32,
        make: impl FnOnce(Cow<'_, M::Value>) -> Option<Row>,
    ) -> Result<Option<Row>>
    where
        K: OrderedCodec + 'static,
        M: Merge,
        M::Value: Codec + Send + Sync + 'static,
    {
        let ks = keyspace.raw();
        let in_memory = || {
            let trees = self.version.layers.iter().rev();
            trees.filter_map(|layer| layer.trees.get(&ks)).any(|t| {
                t.tree
                    .downcast_ref::<Resident<K, M::Value>>()
                    .expect("keyspace id reused with a different type")
                    .get(key)
                    .is_some()
            })
        };
        if M::ADDITIVE || in_memory() {
            return Ok(self.get(keyspace, key)?.and_then(make));
        }
        let mut tables = self.version.tables_for(ks).peekable();
        if tables.peek().is_none() {
            return Ok(None);
        }
        let mut probe = Vec::with_capacity(key.encode_ordered_size());
        key.encode_ordered(&mut probe);
        let cache = &self.store.cache;
        for table in tables {
            let Some((block, range, mut place)) = table.get_at(ks, &probe, cache)? else {
                continue;
            };
            // the newest table that mentions the key decides
            let Some(range) = range else {
                return Ok(None);
            };
            place.lens = lens;
            if let Some(row) = cache.row(place) {
                return Ok(Some(row));
            }
            let value = M::decode_stored(&block[range], Trust::TABLE)
                .map_err(|e| Error::corrupt(table.path(), 0, format!("keyspace {ks}: {e}")))?;
            // what is made of a value is taken to be no larger than it
            let bytes = value.resident_size();
            let row = make(Cow::Owned(value));
            if let Some(row) = &row {
                cache.keep_row(place, row.clone(), bytes);
            }
            return Ok(row);
        }
        Ok(None)
    }

    /// A reader of `keyspace`'s values for keys asked in ascending order:
    /// one lookup per layer in memory, and one forward pass over each
    /// table, so a sorted batch reads each table block at most once.
    pub fn lookup<K, M>(&self, keyspace: KeyspaceId<K, M>) -> Lookup<'_, K, M::Value>
    where
        K: OrderedCodec + 'static,
        M: Merge,
        M::Value: Codec,
    {
        let ks = keyspace.raw();
        Lookup {
            trees: self
                .version
                .layers
                .iter()
                .rev()
                .filter_map(|l| l.trees.get(&ks))
                .map(|t| {
                    t.tree
                        .downcast_ref::<Resident<K, M::Value>>()
                        .expect("keyspace id reused with a different type")
                })
                .collect(),
            tables: self
                .version
                .tables_for(ks)
                .map(|t| t.cursor(ks, Some(&self.store.cache)))
                .collect(),
            ks,
            probe: Vec::new(),
            decode: M::decode_stored,
        }
    }

    /// The live entries of `keyspace` with keys in `range`, in key order.
    pub fn range<K, M>(
        &self,
        keyspace: KeyspaceId<K, M>,
        range: impl RangeBounds<K>,
    ) -> Cursor<'_, K, M>
    where
        K: OrderedCodec + Clone + 'static,
        M: Merge,
        M::Value: Codec,
    {
        let (lower, upper) = (range.start_bound().cloned(), range.end_bound().cloned());
        self.cursor(keyspace, &[], lower, upper, false, None)
    }

    /// [`range`](Self::range), in reverse key order.
    pub fn range_rev<K, M>(
        &self,
        keyspace: KeyspaceId<K, M>,
        range: impl RangeBounds<K>,
    ) -> Cursor<'_, K, M>
    where
        K: OrderedCodec + Clone + 'static,
        M: Merge,
        M::Value: Codec,
    {
        let (lower, upper) = (range.start_bound().cloned(), range.end_bound().cloned());
        self.cursor(keyspace, &[], lower, upper, true, None)
    }

    /// Every run of `keyspace`, newest first, each with its index of type
    /// `I`, which must be registered on the keyspace. Indexes not built yet
    /// are built, or loaded from their table, now.
    pub fn runs_indexed<K, M, I>(
        &self,
        keyspace: KeyspaceId<K, M>,
    ) -> Result<Vec<IndexedRun<'_, K, M, I>>>
    where
        K: OrderedCodec + Clone + 'static,
        M: Merge,
        M::Value: Codec,
        I: 'static,
    {
        let ks = keyspace.raw();
        let kinds = &self.store.keyspaces[&ks].indexes;
        let slot = kinds
            .iter()
            .position(|k| k.id == std::any::TypeId::of::<I>())
            .unwrap_or_else(|| {
                panic!(
                    "index {} is not registered on keyspace {ks}",
                    type_name::<I>()
                )
            });
        let kind = &kinds[slot];
        let mut runs = Vec::new();
        for layer in self.version.layers.iter().rev() {
            if let Some(t) = layer.trees.get(&ks) {
                let tree = t
                    .tree
                    .downcast_ref::<Resident<K, M::Value>>()
                    .expect("keyspace id reused with a different type");
                runs.push(IndexedRun {
                    run: Run::Layer {
                        tree,
                        epoch: layer.epoch,
                    },
                    index: t.indexes.get(slot, kind, &*t.tree),
                    _i: PhantomData,
                });
            }
        }
        for table in self.version.tables_for(ks) {
            if !table.keyspaces().any(|k| k == ks) {
                continue;
            }
            runs.push(IndexedRun {
                index: table_index(table, ks, kind)?,
                run: Run::Table {
                    table,
                    ks,
                    cache: &self.store.cache,
                },
                _i: PhantomData,
            });
        }
        Ok(runs)
    }

    /// A merged cursor over `keyspace` within the bounds, forward or, with
    /// `rev`, backward, with `overlay`, a write tx's own runs of changes,
    /// oldest first, on top.
    pub fn cursor<'a, K, M>(
        &'a self,
        keyspace: KeyspaceId<K, M>,
        overlay: &'a [OverlayRun<K, M>],
        lower: Bound<K>,
        upper: Bound<K>,
        rev: bool,
        tx: Option<&'a TxState>,
    ) -> Cursor<'a, K, M>
    where
        K: OrderedCodec + Clone + 'static,
        M: Merge,
        M::Value: Codec,
    {
        let ks = keyspace.raw();
        let mut sources = Vec::new();
        if !empty_bounds(lower.as_ref(), upper.as_ref()) {
            let (lo, up) = (lower.as_ref(), upper.as_ref());
            for run in overlay.iter().rev() {
                sources.push(Source::overlay(&run.entries, lo, up, rev));
            }
            for layer in self.version.layers.iter().rev() {
                if let Some(t) = layer.trees.get(&ks) {
                    let tree = t
                        .tree
                        .downcast_ref::<Resident<K, M::Value>>()
                        .expect("keyspace id reused with a different type");
                    sources.push(Source::layer(tree, lo, up, rev));
                }
            }
            // a scan within one group opens only the tables that hold
            // some of it
            let group = match K::GROUPED {
                true => group_bounds(lo, up),
                false => None,
            };
            for table in self.version.tables_for(ks) {
                if let Some((prefix, lo, hi)) = &group
                    && !table.may_hold_group(ks, &lo[..*prefix], lo, hi)
                {
                    self.store.cache.filtered_scan();
                    continue;
                }
                sources.push(Source::table(
                    table.cursor(ks, Some(&self.store.cache)),
                    ks,
                    rev,
                ));
            }
        }
        Cursor::new(sources, lower, upper, rev, tx)
    }
}

/// If every key within the bounds is of one group: how many bytes name
/// the group, and the bounds encoded.
fn group_bounds<K: OrderedCodec>(
    lo: Bound<&K>,
    hi: Bound<&K>,
) -> Option<(usize, Vec<u8>, Vec<u8>)> {
    let (Bound::Included(lo) | Bound::Excluded(lo)) = lo else {
        return None;
    };
    let (Bound::Included(hi) | Bound::Excluded(hi)) = hi else {
        return None;
    };
    let encode = |k: &K| {
        let mut b = Vec::with_capacity(k.encode_ordered_size());
        k.encode_ordered(&mut b);
        b
    };
    let (lo, hi) = (encode(lo), encode(hi));
    let prefix = K::group_prefix(&lo)?;
    hi.starts_with(&lo[..prefix]).then_some((prefix, lo, hi))
}

/// Add `amount` to `sum`, which starts as nothing.
pub(super) fn add_amount<'a, M: Merge>(
    sum: &mut Option<Cow<'a, M::Value>>,
    amount: Cow<'a, M::Value>,
) {
    match sum {
        Some(s) => M::add(s.to_mut(), &amount),
        None => *sum = Some(amount),
    }
}

/// Point reads of one keyspace in ascending key order; see
/// [`Snapshot::lookup`].
pub struct Lookup<'a, K, V> {
    /// Layers holding the keyspace, newest first.
    pub(super) trees: Vec<&'a Resident<K, V>>,
    /// Its tables, newest first, each read forward.
    pub(super) tables: Vec<TableCursor<'a>>,
    pub(super) ks: u64,
    pub(super) probe: Vec<u8>,
    /// Reads a value as the keyspace's tables keep it.
    pub(super) decode: fn(&[u8], Trust) -> std::result::Result<V, DecodeError>,
}

impl<'a, K: OrderedCodec, V: Codec + Clone> Lookup<'a, K, V> {
    /// The value of `key`, which must not be less than the last key asked.
    pub fn get(&mut self, key: &K) -> Result<Option<Cow<'a, V>>> {
        for tree in &self.trees {
            if let Some(v) = tree.get(key) {
                return Ok(v.as_ref().map(Cow::Borrowed));
            }
        }
        if self.tables.is_empty() {
            return Ok(None);
        }
        self.probe.clear();
        key.encode_ordered(&mut self.probe);
        let hash = crate::store::filter::key_hash(&self.probe);
        for t in &mut self.tables {
            if !t.may_hold(&self.probe, hash)? {
                continue;
            }
            t.seek(&self.probe)?;
            if let Some((k, v)) = t.current()
                && k == &self.probe[..]
            {
                let v = v
                    .map(|v| (self.decode)(v, Trust::TABLE))
                    .transpose()
                    .map_err(|e| {
                        Error::corrupt(t.path(), 0, format!("keyspace {}: {e}", self.ks))
                    })?;
                return Ok(v.map(Cow::Owned));
            }
        }
        Ok(None)
    }
}
