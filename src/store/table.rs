//! Sorted tables: the on-disk form of a checkpoint.
//!
//! A table holds sorted runs for any number of keyspaces. Keys are stored in
//! their [`OrderedCodec`](crate::store::codec::OrderedCodec) encoding, whose byte
//! order matches the key type's `Ord`, so the table compares raw bytes and
//! never needs to know key or value types.
//!
//! ```text
//! magic "bogsst", format version u16
//! data block*      entries and restart offsets, as they are or compressed,
//!                  then the checksum of what is stored
//! index frame*     a run index's encoding, then its checksum
//! filter*          the keys and groups of a run of blocks, then its checksum
//! index            per keyspace: its totals, the place, length and
//!                  separator of each block, and the offset and length of
//!                  each filter; then the keyspace, name, offset and
//!                  length of each index frame
//! footer           index offset u64 | index len u64 | epoch u64 | index checksum | magic
//! ```
//!
//! A checksum is a `u32`, the low half of the bytes'
//! [stable hash](crate::hash::stable). Counts, lengths and offsets in the
//! index are [varints](crate::store::varint), and a block is placed by the
//! gap between it and the block before, which is nearly always nothing.
//!
//! A block's separator is a key at or below every key in the block and
//! above every key in the block before: the shortest there is, since the
//! index is held in memory whole. A keyspace's first block is given its
//! first key entire, so a read below it never opens the block.
//!
//! An entry is `shared | unshared | value | key suffix | value bytes`, the
//! first three being varints. A key is stored as the bytes it does not
//! share with the key before it: `shared` counts the bytes it does,
//! `unshared` the bytes that follow. `value` is the length of the encoded
//! value shifted left one bit, or `1` for a tombstone, which has no bytes.
//!
//! A keyspace may ask for its blocks to be [compressed](TableBuilder::compress)
//! with LZ4. Each block is then stored as its length and its compressed
//! bytes, unless that saves less than an eighth of it, and the index says
//! of each block which way it is stored. A compressed block is always read
//! through the cache, which holds it as it was before compression: it
//! cannot be read in place, so a mapping does nothing for it.
//!
//! Every [`RESTART_EVERY`]th entry of a block is a restart: it shares
//! nothing, so its key is whole. A block ends with the offset of each
//! restart and their count, as `u32`s, so a point read finds its restart
//! by binary search and walks at most `RESTART_EVERY` entries from it.
//! Fixed-width integers are little endian.
//!
//! Opening a table reads only its footer and index. Data blocks are read on
//! demand, one of two ways, and a table can change between them while it
//! is open:
//!
//! - through a [`BlockCache`] shared by every table in the store, or
//!   straight from disk for compaction: a block is copied out of the file
//!   and its checksum verified each time;
//! - from a [mapping](Table::set_mapped) of the file: no copy and no
//!   cache, the block being the operating system's own page. Its checksum
//!   is verified the first time the block is touched. This is much the
//!   faster while the table fits in memory, and the slower once it does
//!   not, so the store [maps](crate::store::Shared::table_stats) only
//!   what its options give it room for.
//!
//! A read through a mapping cannot report an I/O error: a failing disk
//! ends the process with a fault instead. And the files must not be
//! changed underneath an open store, which nothing in bogkit does.
//!
//! Each [`FILTER_BLOCKS`] blocks of a keyspace are followed by a
//! [filter](crate::store::filter) of the keys in them, and of the groups
//! those keys belong to where the keyspace's keys group. A point read asks
//! the filter before it reads the block, and a scan of one group before it
//! opens the table. Filters are read when first asked and then kept.
//!
//! The index also keeps [`RunTotals`] for each keyspace: how many entries
//! and bytes its run holds, without reading the run.

use std::{
    cell::Cell,
    collections::VecDeque,
    fs::{File, OpenOptions},
    hash::BuildHasher,
    io::{BufWriter, Write},
    ops::Range,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
};

use smallvec::SmallVec;

use crate::hash::{Fixed, Map, checksum};
use crate::{
    error::{Error, IoContext, Result},
    store::{
        filter::{Filter, group_hash, key_hash},
        index::TableIndexes,
        manifest::FORMAT,
        options::{ReadStats, RunTotals},
        varint,
    },
};

/// Opens and closes a table: a name and the [format](FORMAT) version.
const MAGIC: &[u8; 8] = &[
    b'b',
    b'o',
    b'g',
    b's',
    b's',
    b't',
    FORMAT as u8,
    (FORMAT >> 8) as u8,
];
const FOOTER: usize = 8 + 8 + 8 + 4 + 8;
/// The default block size: a block is cut once its entries reach this.
pub(crate) const DEFAULT_BLOCK_SIZE: usize = 4096;
/// Entries between restarts: the most a point read walks in a block.
const RESTART_EVERY: usize = 16;
/// Blocks to a filter. Building one holds a hash for every key in this
/// many blocks and no more, however large the table.
pub(crate) const FILTER_BLOCKS: usize = 1024;

fn shared_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

struct BlockHandle {
    offset: u64,
    /// The length, including the trailing checksum, and [`PACKED`].
    bits: u32,
    /// Which of the table's blocks this is, counting from none.
    nth: u32,
    /// At or below every key in the block, above every key before it.
    sep: Box<[u8]>,
}

/// Set in a handle's `bits` if the block is stored compressed.
const PACKED: u32 = 1 << 31;

impl BlockHandle {
    /// Bytes in the file, including the trailing checksum.
    fn len(&self) -> u32 {
        self.bits & !PACKED
    }

    fn packed(&self) -> bool {
        self.bits & PACKED != 0
    }
}

/// Compress `block` into `out`, behind its length. False if that saves
/// less than an eighth of it, when `out` is not to be used.
fn pack(block: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    varint::put(out, block.len() as u64);
    let head = out.len();
    out.resize(
        head + lz4_flex::block::get_maximum_output_size(block.len()),
        0,
    );
    match lz4_flex::block::compress_into(block, &mut out[head..]) {
        Ok(n) => {
            out.truncate(head + n);
            out.len() <= block.len() - block.len() / 8
        }
        Err(_) => false,
    }
}

/// The block that [`pack`] stored as `stored`; `None` if it is not one.
fn unpack(stored: &[u8]) -> Option<Vec<u8>> {
    let mut at = 0;
    let len: usize = varint::take(stored, stored.len(), &mut at)?
        .try_into()
        .ok()?;
    // LZ4 cannot make a block more than 255 times smaller, so a length
    // past that is damage, not something to allocate
    if len > (stored.len() - at).saturating_mul(255) {
        return None;
    }
    let mut out = vec![0u8; len];
    let n = lz4_flex::block::decompress_into(&stored[at..], &mut out).ok()?;
    (n == len).then_some(out)
}

/// One keyspace's part of a table.
#[derive(Default)]
struct Run {
    totals: RunTotals,
    blocks: Vec<BlockHandle>,
    /// One for each [`FILTER_BLOCKS`] blocks, in order.
    filters: Vec<FilterSlot>,
}

/// Where a filter is in the file and, once it has been asked, the filter.
#[derive(Default)]
struct FilterSlot {
    offset: u64,
    /// Including the trailing checksum; zero if none could be built.
    len: u32,
    loaded: OnceLock<Filter>,
}

/// The shortest key above `below` and at or below `key`, given that
/// `below < key`: `key` as far as the first byte that tells them apart.
fn separator<'a>(below: &[u8], key: &'a [u8]) -> &'a [u8] {
    &key[..(shared_prefix(below, key) + 1).min(key.len())]
}

/// Writes a table. Keyspaces must be begun in ascending id order and keys
/// pushed in ascending encoded order within each.
pub(crate) struct TableBuilder {
    path: PathBuf,
    out: BufWriter<File>,
    block_size: usize,
    offset: u64,
    index: Vec<(u64, Run)>,
    frames: Vec<(u64, String, u64, u32)>,
    block: Vec<u8>,
    /// Whether the open keyspace's blocks are compressed, and room to
    /// compress one in.
    compress: bool,
    packed: Vec<u8>,
    /// The open block's separator, once it has an entry.
    block_sep: Option<Vec<u8>>,
    /// Whether the keyspace has a block before the open one.
    follows: bool,
    /// Blocks cut so far.
    blocks: u32,
    /// The hashes of the keys, and groups, pushed since the last filter.
    hashes: Vec<u64>,
    /// How many bytes of a key name its group, in the open keyspace.
    group_prefix: fn(&[u8]) -> Option<usize>,
    /// The group of the key last pushed, if it had one.
    group: Option<Vec<u8>>,
    /// Where each restart of the open block begins.
    restarts: Vec<u32>,
    /// Entries since the last restart.
    since_restart: usize,
    /// The key last pushed to the open block.
    last_key: Vec<u8>,
}

impl TableBuilder {
    /// Create a new table file; fails if it already exists. Blocks are cut
    /// once their entries reach `block_size` bytes.
    pub fn create(path: &Path, block_size: usize) -> Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .ctx("creating table", path)?;
        let mut out = BufWriter::new(file);
        out.write_all(MAGIC).ctx("writing table", path)?;
        Ok(TableBuilder {
            path: path.to_path_buf(),
            out,
            block_size,
            offset: MAGIC.len() as u64,
            index: Vec::new(),
            frames: Vec::new(),
            block: Vec::with_capacity(block_size * 2),
            compress: false,
            packed: Vec::new(),
            block_sep: None,
            follows: false,
            blocks: 0,
            hashes: Vec::new(),
            group_prefix: |_| None,
            group: None,
            restarts: Vec::new(),
            since_restart: 0,
            last_key: Vec::new(),
        })
    }

    pub fn begin_keyspace(&mut self, ks: u64) -> Result<()> {
        self.cut_block()?;
        self.cut_filter()?;
        self.group_prefix = |_| None;
        self.compress = false;
        if let Some((prev, _)) = self.index.last() {
            assert!(*prev < ks, "keyspaces out of order");
        }
        self.index.push((ks, Run::default()));
        self.follows = false;
        Ok(())
    }

    /// Say how the keyspace just begun groups its keys: how many bytes
    /// at the front of an encoded key name its group, if any do.
    pub fn group_by(&mut self, prefix: fn(&[u8]) -> Option<usize>) {
        self.group_prefix = prefix;
    }

    /// Compress the blocks of the keyspace just begun, those that are the
    /// smaller for it.
    pub fn compress(&mut self, compress: bool) {
        self.compress = compress;
    }

    /// Add a row: its encoded key and value, or `None` for a tombstone.
    pub fn push(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        let (_, run) = self.index.last_mut().expect("push before begin_keyspace");
        run.totals.entries += 1;
        run.totals.key_bytes += key.len() as u64;
        match value {
            Some(v) => run.totals.value_bytes += v.len() as u64,
            None => run.totals.tombstones += 1,
        }
        self.hashes.push(key_hash(key));
        // keys of a group are together and all start with its prefix, so
        // a key that does not start with the last prefix opens a group
        if !(self.group.as_deref()).is_some_and(|g| key.starts_with(g)) {
            self.group = (self.group_prefix)(key).map(|n| key[..n].to_vec());
            if let Some(group) = &self.group {
                self.hashes.push(group_hash(group));
            }
        }
        if self.block_sep.is_none() {
            // `last_key` is still the last key of the block before
            self.block_sep = Some(match self.follows {
                true => separator(&self.last_key, key).to_vec(),
                false => key.to_vec(),
            });
        }
        let shared = if self.restarts.is_empty() || self.since_restart == RESTART_EVERY {
            self.restarts.push(self.block.len() as u32);
            self.since_restart = 0;
            0
        } else {
            shared_prefix(&self.last_key, key)
        };
        self.since_restart += 1;
        varint::put(&mut self.block, shared as u64);
        varint::put(&mut self.block, (key.len() - shared) as u64);
        varint::put(&mut self.block, value.map_or(1, |v| (v.len() as u64) << 1));
        self.block.extend_from_slice(&key[shared..]);
        if let Some(value) = value {
            self.block.extend_from_slice(value);
        }
        self.last_key.clear();
        self.last_key.extend_from_slice(key);
        if self.block.len() >= self.block_size {
            self.cut_block()?;
        }
        Ok(())
    }

    /// Keep `frame`, the encoding of run index `name` over keyspace `ks`,
    /// in the table.
    pub fn index_frame(&mut self, ks: u64, name: &str, frame: &[u8]) -> Result<()> {
        self.cut_block()?;
        self.out.write_all(frame).ctx("writing table", &self.path)?;
        self.out
            .write_all(&checksum(frame).to_le_bytes())
            .ctx("writing table", &self.path)?;
        let len = frame.len() as u32 + 4;
        self.frames.push((ks, name.to_string(), self.offset, len));
        self.offset += len as u64;
        Ok(())
    }

    fn cut_block(&mut self) -> Result<()> {
        let Some(sep) = self.block_sep.take() else {
            return Ok(());
        };
        self.follows = true;
        for at in &self.restarts {
            self.block.extend(at.to_le_bytes());
        }
        self.block
            .extend((self.restarts.len() as u32).to_le_bytes());
        self.restarts.clear();
        self.since_restart = 0;
        let packed = self.compress && pack(&self.block, &mut self.packed);
        let stored = if packed { &self.packed } else { &self.block };
        self.out
            .write_all(stored)
            .and_then(|_| self.out.write_all(&checksum(stored).to_le_bytes()))
            .ctx("writing table", &self.path)?;
        let len = stored.len() as u32 + 4;
        assert!(len < PACKED, "a block of 2 GiB");
        let (_, run) = self
            .index
            .last_mut()
            .expect("a block belongs to a keyspace");
        run.totals.block_bytes += len as u64;
        run.blocks.push(BlockHandle {
            offset: self.offset,
            bits: len | if packed { PACKED } else { 0 },
            nth: self.blocks,
            sep: sep.into(),
        });
        self.blocks += 1;
        self.offset += len as u64;
        self.block.clear();
        let (_, run) = self.index.last().expect("a block belongs to a keyspace");
        if run.blocks.len() % FILTER_BLOCKS == 0 {
            self.cut_filter()?;
        }
        Ok(())
    }

    /// Write the filter of the blocks cut since the last one.
    fn cut_filter(&mut self) -> Result<()> {
        if self.hashes.is_empty() {
            return Ok(());
        }
        let mut slot = FilterSlot::default();
        if let Some(filter) = Filter::build(&mut self.hashes) {
            let mut bytes = Vec::with_capacity(filter.bytes());
            filter.encode(&mut bytes);
            bytes.extend(checksum(&bytes).to_le_bytes());
            self.out
                .write_all(&bytes)
                .ctx("writing table", &self.path)?;
            slot.offset = self.offset;
            slot.len = bytes.len() as u32;
            self.offset += bytes.len() as u64;
        }
        let (_, run) = self.index.last_mut().expect("keys belong to a keyspace");
        run.filters.push(slot);
        self.hashes.clear();
        // the next filter holds the group of its first key, whether or
        // not the group began before it
        self.group = None;
        Ok(())
    }

    /// Write the index and footer, then fsync. `epoch` is the newest epoch
    /// the table covers.
    pub fn finish(mut self, epoch: u64) -> Result<()> {
        self.cut_block()?;
        self.cut_filter()?;
        let mut index = Vec::new();
        let keyspaces: Vec<_> = self
            .index
            .iter()
            .filter(|(_, run)| !run.blocks.is_empty())
            .collect();
        varint::put(&mut index, keyspaces.len() as u64);
        // each block is placed by how far it starts past the one before
        let mut end = 0;
        for (ks, run) in keyspaces {
            index.extend(ks.to_le_bytes());
            let t = &run.totals;
            for n in [t.entries, t.tombstones, t.key_bytes, t.value_bytes] {
                varint::put(&mut index, n);
            }
            varint::put(&mut index, run.blocks.len() as u64);
            for b in &run.blocks {
                varint::put(&mut index, b.offset - end);
                varint::put(&mut index, (b.len() as u64) << 1 | b.packed() as u64);
                varint::put(&mut index, b.sep.len() as u64);
                index.extend(&b.sep);
                end = b.offset + b.len() as u64;
            }
            varint::put(&mut index, run.filters.len() as u64);
            for f in &run.filters {
                varint::put(&mut index, f.offset);
                varint::put(&mut index, f.len as u64);
            }
        }
        varint::put(&mut index, self.frames.len() as u64);
        for (ks, name, offset, len) in &self.frames {
            index.extend(ks.to_le_bytes());
            varint::put(&mut index, name.len() as u64);
            index.extend(name.as_bytes());
            varint::put(&mut index, *offset);
            varint::put(&mut index, *len as u64);
        }
        let mut footer = Vec::with_capacity(FOOTER);
        footer.extend(self.offset.to_le_bytes());
        footer.extend((index.len() as u64).to_le_bytes());
        footer.extend(epoch.to_le_bytes());
        footer.extend(checksum(&index).to_le_bytes());
        footer.extend(MAGIC);

        let path = self.path;
        self.out.write_all(&index).ctx("writing table", &path)?;
        self.out.write_all(&footer).ctx("writing table", &path)?;
        let file = self
            .out
            .into_inner()
            .map_err(|e| e.into_error())
            .ctx("writing table", &path)?;
        file.sync_all().ctx("syncing table", &path)
    }
}

/// An open table: its index in memory, its blocks on disk.
pub(crate) struct Table {
    /// Unique within the store; names this table's blocks in the cache.
    number: u64,
    path: PathBuf,
    file: File,
    /// Bytes on disk.
    size: u64,
    epoch: u64,
    index: Map<u64, Run>,
    /// Run index frames: (keyspace, name) to offset and length with checksum.
    frames: Map<(u64, String), (u64, u32)>,
    /// Run indexes loaded so far.
    indexes: TableIndexes,
    /// Data blocks, over every keyspace.
    blocks: u32,
    /// Bytes of the blocks stored as they are, which a mapping can serve.
    plain_bytes: u64,
    /// The file mapped, from the first time the table is served that way
    /// until it is dropped.
    map: OnceLock<Mapping>,
    /// Whether reads go to the mapping.
    mapped: AtomicBool,
    /// Blocks read since [`take_reads`](Self::take_reads), near enough.
    reads: AtomicU64,
    /// Reads so far, the older counting for less: an `f64`'s bits, kept
    /// by the store's [plan](crate::store::tier).
    heat: AtomicU64,
}

struct Mapping {
    map: memmap2::Mmap,
    /// A bit per block: its checksum has been verified.
    checked: Box<[AtomicU64]>,
}

/// One in this many block reads is counted, as this many: a table's
/// count is one word that every reader would otherwise write.
const READ_SAMPLE: u32 = 32;

/// A block's entries: a copy of them, or the table's mapping.
pub(crate) enum Block<'a> {
    Owned(Arc<[u8]>),
    Mapped(&'a [u8]),
}

impl std::ops::Deref for Block<'_> {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            Block::Owned(b) => b,
            Block::Mapped(b) => b,
        }
    }
}

/// A cursor over the index bytes.
struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let end = self.at.checked_add(n).filter(|&end| end <= self.b.len())?;
        let s = &self.b[self.at..end];
        self.at = end;
        Some(s)
    }
    fn var(&mut self) -> Option<u64> {
        varint::take(self.b, self.b.len(), &mut self.at)
    }
    fn len(&mut self) -> Option<usize> {
        self.var()?.try_into().ok()
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

/// One entry of a verified block.
struct Entry {
    /// Bytes of the key shared with the entry before.
    shared: usize,
    /// The rest of the key.
    suffix: Range<usize>,
    /// The value, or `None` for a tombstone.
    value: Option<Range<usize>>,
    /// Where the next entry starts.
    next: usize,
}

/// Where a block's entries end and how many restarts follow them. An
/// error is the offset that makes no sense.
fn block_layout(block: &[u8]) -> Result<(usize, usize), usize> {
    let count_at = block.len().checked_sub(4).ok_or(0usize)?;
    let count = u32::from_le_bytes(block[count_at..].try_into().unwrap()) as usize;
    let end = count
        .checked_mul(4)
        .and_then(|bytes| count_at.checked_sub(bytes))
        .ok_or(count_at)?;
    Ok((end, count))
}

/// The entry at `at` in a block whose entries end at `end`, or `None` at
/// the end. An error is the offset that makes no sense.
#[inline]
fn entry_at(block: &[u8], end: usize, at: usize) -> Result<Option<Entry>, usize> {
    if at == end {
        return Ok(None);
    }
    let mut p = at;
    let shared = varint::take(block, end, &mut p).ok_or(at)? as usize;
    let unshared = varint::take(block, end, &mut p).ok_or(at)? as usize;
    let value = varint::take(block, end, &mut p).ok_or(at)?;
    let key_end = p.checked_add(unshared).filter(|&e| e <= end).ok_or(p)?;
    let (value, next) = if value & 1 == 1 {
        (None, key_end)
    } else {
        let value_end = key_end
            .checked_add((value >> 1) as usize)
            .filter(|&e| e <= end)
            .ok_or(key_end)?;
        (Some(key_end..value_end), value_end)
    };
    Ok(Some(Entry {
        shared,
        suffix: p..key_end,
        value,
        next,
    }))
}

/// The offset of the last of a block's `restarts` whose key is at or
/// before `probe`; `None` if the block's first key is past it.
fn restart_before(
    block: &[u8],
    end: usize,
    restarts: usize,
    probe: &[u8],
) -> Result<Option<usize>, usize> {
    let offset = |i: usize| {
        let at = end + 4 * i;
        u32::from_le_bytes(block[at..at + 4].try_into().unwrap()) as usize
    };
    // restarts below `lo` are at or before the probe, those from `hi` past it
    let (mut lo, mut hi) = (0, restarts);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let at = offset(mid);
        let entry = entry_at(block, end, at)?
            .filter(|e| e.shared == 0)
            .ok_or(at)?;
        if &block[entry.suffix] <= probe {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo.checked_sub(1).map(offset))
}

impl Table {
    /// Open a table, reading and checking its footer and index.
    pub fn open(path: &Path, number: u64) -> Result<Table> {
        let corrupt = |offset: u64, why: &str| Error::corrupt(path, offset, why);
        let file = File::open(path).ctx("opening table", path)?;
        let size = file.metadata().ctx("opening table", path)?.len();
        if size < (MAGIC.len() + FOOTER) as u64 {
            return Err(corrupt(0, "too short to be a table"));
        }
        let mut head = [0u8; 8];
        file.read_exact_at(&mut head, 0)
            .ctx("reading table", path)?;
        if head[..6] != MAGIC[..6] {
            return Err(corrupt(0, "not a table"));
        }
        if &head != MAGIC {
            return Err(Error::Format {
                found: u16::from_le_bytes([head[6], head[7]]) as u32,
                supported: FORMAT,
            });
        }

        let footer_at = size - FOOTER as u64;
        let mut footer = [0u8; FOOTER];
        file.read_exact_at(&mut footer, footer_at)
            .ctx("reading table", path)?;
        let field = |at: usize| u64::from_le_bytes(footer[at..at + 8].try_into().unwrap());
        let (index_at, index_len, epoch) = (field(0), field(8), field(16));
        let crc = u32::from_le_bytes(footer[24..28].try_into().unwrap());
        if &footer[28..] != MAGIC {
            return Err(corrupt(footer_at, "bad footer magic"));
        }
        if index_at
            .checked_add(index_len)
            .is_none_or(|end| end != footer_at)
        {
            return Err(corrupt(footer_at, "index does not end at the footer"));
        }

        let mut raw = vec![0u8; index_len as usize];
        file.read_exact_at(&mut raw, index_at)
            .ctx("reading table", path)?;
        if checksum(&raw) != crc {
            return Err(corrupt(index_at, "index checksum mismatch"));
        }
        let truncated = || corrupt(index_at, "index truncated");
        // a region of the file before the index, as an offset and length
        let region = |offset: u64, len: u64| {
            let end = offset.checked_add(len).filter(|&end| end <= index_at)?;
            let len = u32::try_from(len).ok().filter(|&len| len >= 4)?;
            (offset >= MAGIC.len() as u64).then_some((end, len))
        };
        let mut r = Reader { b: &raw, at: 0 };
        let mut index = Map::default();
        let mut end = 0u64;
        let mut nth = 0u32;
        let mut plain_bytes = 0u64;
        for _ in 0..r.var().ok_or_else(truncated)? {
            let ks = r.u64().ok_or_else(truncated)?;
            let mut var = || r.var().ok_or_else(truncated);
            let mut totals = RunTotals {
                entries: var()?,
                tombstones: var()?,
                key_bytes: var()?,
                value_bytes: var()?,
                block_bytes: 0,
            };
            let n = r.len().ok_or_else(truncated)?;
            // every block takes at least three bytes of index
            let mut blocks: Vec<BlockHandle> = Vec::with_capacity(n.min(raw.len() / 3));
            for _ in 0..n {
                let gap = r.var().ok_or_else(truncated)?;
                let len = r.var().ok_or_else(truncated)?;
                let (len, packed) = (len >> 1, len & 1 == 1);
                let sep_len = r.len().ok_or_else(truncated)?;
                let sep: Box<[u8]> = r.take(sep_len).ok_or_else(truncated)?.into();
                let offset = end.checked_add(gap);
                let place = offset.and_then(|o| Some((o, region(o, len)?)));
                let Some((offset, (next, len))) = place.filter(|(_, (_, len))| *len < PACKED)
                else {
                    return Err(corrupt(index_at, "block outside the data region"));
                };
                if blocks.last().is_some_and(|b| b.sep >= sep) {
                    return Err(corrupt(index_at, "blocks out of order"));
                }
                totals.block_bytes += len as u64;
                if !packed {
                    plain_bytes += len as u64;
                }
                blocks.push(BlockHandle {
                    offset,
                    bits: len | if packed { PACKED } else { 0 },
                    nth,
                    sep,
                });
                nth = nth
                    .checked_add(1)
                    .ok_or_else(|| corrupt(index_at, "too many blocks"))?;
                end = next;
            }
            let n = r.len().ok_or_else(truncated)?;
            if n != blocks.len().div_ceil(FILTER_BLOCKS) {
                return Err(corrupt(index_at, "filters do not match the blocks"));
            }
            let mut filters = Vec::with_capacity(n);
            for _ in 0..n {
                let offset = r.var().ok_or_else(truncated)?;
                let len = r.var().ok_or_else(truncated)?;
                let len = match len {
                    0 => 0,
                    _ => match region(offset, len) {
                        Some((_, len)) => len,
                        None => return Err(corrupt(index_at, "filter outside the data region")),
                    },
                };
                filters.push(FilterSlot {
                    offset,
                    len,
                    loaded: OnceLock::new(),
                });
            }
            index.insert(
                ks,
                Run {
                    totals,
                    blocks,
                    filters,
                },
            );
        }
        let mut frames = Map::default();
        for _ in 0..r.var().ok_or_else(truncated)? {
            let ks = r.u64().ok_or_else(truncated)?;
            let name_len = r.len().ok_or_else(truncated)?;
            let name = r.take(name_len).ok_or_else(truncated)?;
            let name = String::from_utf8(name.to_vec())
                .map_err(|_| corrupt(index_at, "index frame name is not utf-8"))?;
            let offset = r.var().ok_or_else(truncated)?;
            let len = r.var().ok_or_else(truncated)?;
            let Some((_, len)) = region(offset, len) else {
                return Err(corrupt(index_at, "index frame outside the data region"));
            };
            frames.insert((ks, name), (offset, len));
        }
        if r.at != raw.len() {
            return Err(corrupt(index_at, "trailing bytes in index"));
        }

        Ok(Table {
            number,
            path: path.to_path_buf(),
            file,
            size,
            epoch,
            index,
            frames,
            indexes: TableIndexes::default(),
            blocks: nth,
            plain_bytes,
            map: OnceLock::new(),
            mapped: AtomicBool::new(false),
            reads: AtomicU64::new(0),
            heat: AtomicU64::new(0f64.to_bits()),
        })
    }

    /// Whether reads are served from a mapping of the file.
    pub fn is_mapped(&self) -> bool {
        self.mapped.load(Relaxed)
    }

    /// Serve reads from a mapping of the file, or stop. Readers holding
    /// blocks of the mapping keep them either way: it lasts as long as
    /// the table. Stopping gives the mapping's pages back.
    pub fn set_mapped(&self, mapped: bool) -> Result<()> {
        if mapped {
            if self.map.get().is_none() {
                // SAFETY: a table file is written once, before it is opened
                // here, and from then on only read and unlinked, neither of
                // which changes the bytes mapped.
                let map =
                    unsafe { memmap2::Mmap::map(&self.file) }.ctx("mapping table", &self.path)?;
                if map.len() as u64 != self.size {
                    return Err(self.corrupt(0, "table changed size while open"));
                }
                let words = (self.blocks as usize).div_ceil(64);
                let checked = (0..words).map(|_| AtomicU64::new(0)).collect();
                // a racing caller mapped it first: one mapping is enough
                let _ = self.map.set(Mapping { map, checked });
            }
            self.mapped.store(true, Relaxed);
        } else if self.mapped.swap(false, Relaxed)
            && let Some(m) = self.map.get()
        {
            // SAFETY: the mapping is of a file and read-only, so a page
            // given back is read from the file again if it is touched.
            // Failing to give pages back loses nothing.
            let _ = unsafe { m.map.unchecked_advise(memmap2::UncheckedAdvice::DontNeed) };
        }
        Ok(())
    }

    /// Blocks read since this was last asked, to within the sampling.
    pub fn take_reads(&self) -> u64 {
        self.reads.swap(0, Relaxed)
    }

    /// Blocks read since [`take_reads`](Self::take_reads) was last called.
    pub fn peek_reads(&self) -> u64 {
        self.reads.load(Relaxed)
    }

    pub fn heat(&self) -> f64 {
        f64::from_bits(self.heat.load(Relaxed))
    }

    pub fn set_heat(&self, heat: f64) {
        self.heat.store(heat.to_bits(), Relaxed);
    }

    #[inline]
    fn count_read(&self) {
        thread_local! {
            static TICK: Cell<u32> = const { Cell::new(0) };
        }
        let due = TICK.with(|t| {
            let n = t.get().wrapping_add(1);
            t.set(n);
            n % READ_SAMPLE == 0
        });
        if due {
            self.reads.fetch_add(READ_SAMPLE as u64, Relaxed);
        }
    }

    /// The run indexes loaded so far.
    pub(crate) fn indexes(&self) -> &TableIndexes {
        &self.indexes
    }

    /// The checked frame of run index `name` over keyspace `ks`, if the
    /// table keeps one.
    pub(crate) fn aux_frame(&self, ks: u64, name: &str) -> Result<Option<Vec<u8>>> {
        let Some(&(offset, len)) = self.frames.get(&(ks, name.to_string())) else {
            return Ok(None);
        };
        let mut buf = vec![0u8; len as usize];
        self.file
            .read_exact_at(&mut buf, offset)
            .ctx("reading table", &self.path)?;
        let (frame, crc) = buf.split_at(buf.len() - 4);
        if checksum(frame) != u32::from_le_bytes(crc.try_into().unwrap()) {
            return Err(self.corrupt(offset, "index frame checksum mismatch"));
        }
        buf.truncate(buf.len() - 4);
        Ok(Some(buf))
    }

    pub fn number(&self) -> u64 {
        self.number
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Bytes on disk.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Bytes of the blocks stored as they are: what a mapping of the
    /// table would serve, the rest being compressed.
    pub fn plain_bytes(&self) -> u64 {
        self.plain_bytes
    }

    /// Estimated bytes the in-memory index holds.
    pub fn index_bytes(&self) -> usize {
        self.index
            .values()
            .flat_map(|run| &run.blocks)
            .map(|b| size_of::<BlockHandle>() + b.sep.len())
            .sum()
    }

    /// Estimated bytes of the filters read so far.
    pub fn filter_bytes(&self) -> usize {
        let slots = self.index.values().flat_map(|run| &run.filters);
        slots
            .filter_map(|f| f.loaded.get())
            .map(Filter::bytes)
            .sum()
    }

    /// The filter over block `block` of `run`, read now if it has not
    /// been. `None` if the table has none for it.
    fn filter<'a>(&self, run: &'a Run, block: usize) -> Result<Option<&'a Filter>> {
        let Some(slot) = run.filters.get(block / FILTER_BLOCKS) else {
            return Ok(None);
        };
        if slot.len == 0 {
            return Ok(None);
        }
        if let Some(filter) = slot.loaded.get() {
            return Ok(Some(filter));
        }
        let mut buf = vec![0u8; slot.len as usize];
        self.file
            .read_exact_at(&mut buf, slot.offset)
            .ctx("reading table", &self.path)?;
        let (bytes, sum) = buf.split_at(buf.len() - 4);
        if checksum(bytes) != u32::from_le_bytes(sum.try_into().unwrap()) {
            return Err(self.corrupt(slot.offset, "filter checksum mismatch"));
        }
        let filter = Filter::decode(bytes)
            .ok_or_else(|| self.corrupt(slot.offset, "filter makes no sense"))?;
        // a racing reader read it too: either copy will do
        Ok(Some(slot.loaded.get_or_init(|| filter)))
    }

    /// Whether keyspace `ks` may hold rows of the group `prefix` names,
    /// all of whose keys lie from `lo` to `hi`. False only if it holds
    /// none. A filter that cannot be read is no reason to skip the
    /// table: the scan will meet whatever is wrong with the file.
    pub fn may_hold_group(&self, ks: u64, prefix: &[u8], lo: &[u8], hi: &[u8]) -> bool {
        let Some(run) = self.index.get(&ks) else {
            return false;
        };
        let block_of = |key: &[u8]| {
            run.blocks
                .partition_point(|b| &*b.sep <= key)
                .checked_sub(1)
        };
        let Some(last) = block_of(hi) else {
            return false;
        };
        let first = block_of(lo).unwrap_or(0);
        let hash = group_hash(prefix);
        (first / FILTER_BLOCKS..=last / FILTER_BLOCKS).any(|f| {
            match self.filter(run, f * FILTER_BLOCKS) {
                Ok(Some(filter)) => filter.may_hold(hash),
                _ => true,
            }
        })
    }

    /// What keyspace `ks`'s run in this table holds; nothing, if it has
    /// none.
    pub fn totals(&self, ks: u64) -> RunTotals {
        self.index
            .get(&ks)
            .map(|run| run.totals)
            .unwrap_or_default()
    }

    /// Data blocks in keyspace `ks`.
    #[cfg(test)]
    pub fn blocks(&self, ks: u64) -> usize {
        self.index.get(&ks).map_or(0, |run| run.blocks.len())
    }

    /// Whether this table has a run for keyspace `ks`.
    pub fn holds(&self, ks: u64) -> bool {
        self.index.contains_key(&ks)
    }

    pub fn keyspaces(&self) -> impl Iterator<Item = u64> + '_ {
        self.index.keys().copied()
    }

    fn corrupt(&self, offset: u64, why: &str) -> Error {
        Error::corrupt(&self.path, offset, why)
    }

    /// The encoded value stored for `key` in keyspace `ks`, as a block and
    /// the value's byte range within it. `None` if this table does not
    /// mention the key; a tombstone is a hit with no range.
    #[allow(clippy::type_complexity)]
    pub fn get(
        &self,
        ks: u64,
        key: &[u8],
        cache: &BlockCache,
    ) -> Result<Option<(Block<'_>, Option<Range<usize>>)>> {
        Ok(self.get_at(ks, key, cache)?.map(|(block, v, _)| (block, v)))
    }

    /// [`get`](Self::get), and the [place](RowPlace) of what it found:
    /// the same for every read of the entry while the table lasts.
    #[allow(clippy::type_complexity)]
    pub fn get_at(
        &self,
        ks: u64,
        key: &[u8],
        cache: &BlockCache,
    ) -> Result<Option<(Block<'_>, Option<Range<usize>>, RowPlace)>> {
        let Some(run) = self.index.get(&ks) else {
            return Ok(None);
        };
        let blocks = &run.blocks;
        // the last block whose separator is at or before the key is the
        // only one that can hold it
        let i = blocks.partition_point(|b| &*b.sep <= key);
        let Some(handle) = i.checked_sub(1).map(|i| &blocks[i]) else {
            return Ok(None);
        };
        if let Some(filter) = self.filter(run, i - 1)?
            && !filter.may_hold(key_hash(key))
        {
            cache.counters().filtered.fetch_add(1, Relaxed);
            return Ok(None);
        }
        let block = self.block(handle, Some(cache))?;
        let bad = |o| self.bad_entry(handle, o);
        let (end, restarts) = block_layout(&block).map_err(bad)?;
        let mut found = None;
        // and in it, the run after the last restart at or before the key
        if let Some(mut at) = restart_before(&block, end, restarts, key).map_err(bad)? {
            let mut cur: SmallVec<[u8; 64]> = SmallVec::new();
            while let Some(e) = entry_at(&block, end, at).map_err(bad)? {
                if e.shared > cur.len() {
                    return Err(bad(at));
                }
                cur.truncate(e.shared);
                cur.extend_from_slice(&block[e.suffix]);
                match cur[..].cmp(key) {
                    std::cmp::Ordering::Less => at = e.next,
                    std::cmp::Ordering::Equal => {
                        found = Some((e.value, at));
                        break;
                    }
                    std::cmp::Ordering::Greater => break,
                }
            }
        }
        cache.probed(found.is_some());
        Ok(found.map(|(v, at)| {
            let place = RowPlace {
                table: self.number,
                block: handle.offset,
                at: at as u32,
                lens: 0,
            };
            (block, v, place)
        }))
    }

    fn bad_entry(&self, handle: &BlockHandle, at: usize) -> Error {
        self.corrupt(handle.offset + at as u64, "entry runs past its block")
    }

    /// A block's entries: from the mapping if the table is served that
    /// way and the block is stored as it is, else from the cache if one
    /// is given, else from disk.
    fn block(&self, handle: &BlockHandle, cache: Option<&BlockCache>) -> Result<Block<'_>> {
        self.count_read();
        let len = handle.len() as usize;
        let sound = |entries: &[u8], sum: &[u8]| {
            if checksum(entries) != u32::from_le_bytes(sum.try_into().unwrap()) {
                return Err(self.corrupt(handle.offset, "block checksum mismatch"));
            }
            Ok(())
        };
        if !handle.packed()
            && self.is_mapped()
            && let Some(m) = self.map.get()
        {
            let at = handle.offset as usize;
            let (entries, sum) = m.map[at..at + len].split_at(len - 4);
            // checked once: after that the page is the kernel's to keep
            // or to read again, as any file's is
            let (word, bit) = (&m.checked[handle.nth as usize / 64], 1 << (handle.nth % 64));
            if word.load(Relaxed) & bit == 0 {
                sound(entries, sum)?;
                word.fetch_or(bit, Relaxed);
            }
            if let Some(cache) = cache {
                cache.counters().mapped.fetch_add(1, Relaxed);
            }
            return Ok(Block::Mapped(entries));
        }
        let read = || {
            let mut buf = vec![0u8; len];
            self.file
                .read_exact_at(&mut buf, handle.offset)
                .ctx("reading table", &self.path)?;
            let (stored, sum) = buf.split_at(len - 4);
            sound(stored, sum)?;
            if handle.packed() {
                let Some(entries) = unpack(stored) else {
                    return Err(self.corrupt(handle.offset, "block does not decompress"));
                };
                return Ok(entries.into());
            }
            buf.truncate(len - 4);
            Ok(buf.into())
        };
        match cache {
            Some(cache) => cache.get_or_load((self.number, handle.offset), read),
            None => read(),
        }
        .map(Block::Owned)
    }

    /// A cursor over keyspace `ks`, before its first entry. With no cache,
    /// blocks are read straight from disk and not kept.
    pub fn cursor<'a>(&'a self, ks: u64, cache: Option<&'a BlockCache>) -> TableCursor<'a> {
        TableCursor {
            table: self,
            run: self.index.get(&ks),
            blocks: self.index.get(&ks).map_or(&[], |run| &run.blocks[..]),
            cache,
            bi: 0,
            block: None,
            end: 0,
            restarts: 0,
            key: Vec::new(),
            cur: None,
            at: 0,
            started: false,
            entries: Vec::new(),
            keys: Vec::new(),
            ei: 0,
        }
    }
}

/// Walks one keyspace of a table in key order, a block at a time, forward
/// or backward.
pub(crate) struct TableCursor<'a> {
    table: &'a Table,
    run: Option<&'a Run>,
    blocks: &'a [BlockHandle],
    cache: Option<&'a BlockCache>,
    /// The loaded block's index; `blocks.len()` once exhausted.
    bi: usize,
    block: Option<Block<'a>>,
    /// Where the loaded block's entries end, and its restart count.
    end: usize,
    restarts: usize,
    /// The current entry's key, whole.
    key: Vec<u8>,
    /// The current entry: its value's range, `None` for a tombstone, and
    /// the next entry's offset.
    cur: Option<(Option<Range<usize>>, usize)>,
    /// Where the current entry starts, walking forward; past everything
    /// when walking backward, so a forward seek never jumps from there.
    at: usize,
    started: bool,
    /// Walking backward: every entry of the loaded block, as its key's
    /// range in `keys`, its value's range and the next entry's offset;
    /// and the current one's index.
    entries: Vec<(Range<usize>, Option<Range<usize>>, usize)>,
    keys: Vec<u8>,
    ei: usize,
}

impl<'a> TableCursor<'a> {
    pub fn path(&self) -> &'a Path {
        &self.table.path
    }

    /// The current entry's encoded key and value; no value is a tombstone.
    pub fn current(&self) -> Option<(&[u8], Option<&[u8]>)> {
        let (value, _) = self.cur.as_ref()?;
        let block = self.block.as_deref()?;
        Some((&self.key, value.clone().map(|v| &block[v])))
    }

    /// Whether the table may hold `key`, whose [hash](key_hash) is
    /// `hash`: false only if it does not, in which case there is no call
    /// to [`seek`](Self::seek) for it.
    pub fn may_hold(&self, key: &[u8], hash: u64) -> Result<bool> {
        let Some(run) = self.run else {
            return Ok(false);
        };
        let Some(block) = (self.blocks.partition_point(|b| &*b.sep <= key)).checked_sub(1) else {
            return Ok(false);
        };
        match self.table.filter(run, block)? {
            Some(filter) if !filter.may_hold(hash) => {
                if let Some(cache) = self.cache {
                    cache.counters().filtered.fetch_add(1, Relaxed);
                }
                Ok(false)
            }
            _ => Ok(true),
        }
    }

    /// Move to the first entry, if not yet started.
    pub fn start(&mut self) -> Result<()> {
        if !self.started {
            self.started = true;
            self.load(0)?;
        }
        Ok(())
    }

    /// Move to the next entry.
    pub fn advance(&mut self) -> Result<()> {
        self.start()?;
        match self.cur.take() {
            Some((_, next)) => self.read_from(next),
            None => Ok(()),
        }
    }

    /// Move forward to the first entry whose key is at or past `probe`.
    /// Never moves backward.
    pub fn seek(&mut self, probe: &[u8]) -> Result<()> {
        self.start()?;
        if self.current().is_none_or(|(k, _)| k >= probe) {
            return Ok(());
        }
        // the last block starting at or before the probe; later blocks all
        // start past it
        let target = self
            .blocks
            .partition_point(|b| &*b.sep <= probe)
            .saturating_sub(1)
            .max(self.bi);
        if target != self.bi {
            self.load(target)?;
        }
        // and in it, the last restart at or before the probe, if that is
        // ahead of here
        if self.cur.is_some()
            && let Some(block) = self.block.as_deref()
        {
            let restart = restart_before(block, self.end, self.restarts, probe)
                .map_err(|o| self.table.bad_entry(&self.blocks[self.bi], o))?;
            if let Some(at) = restart.filter(|&at| at > self.at) {
                self.key.clear();
                self.read_from(at)?;
            }
        }
        while self.current().is_some_and(|(k, _)| k < probe) {
            self.advance()?;
        }
        Ok(())
    }

    /// Move to the last entry, if not yet started, to walk backward.
    pub fn start_back(&mut self) -> Result<()> {
        if !self.started {
            self.started = true;
            self.load_back(self.blocks.len().checked_sub(1))?;
        }
        Ok(())
    }

    /// Move to the previous entry.
    pub fn retreat(&mut self) -> Result<()> {
        self.start_back()?;
        if self.cur.is_none() {
            return Ok(());
        }
        if self.ei > 0 {
            self.set_back(self.ei - 1);
            Ok(())
        } else {
            self.load_back(self.bi.checked_sub(1))
        }
    }

    /// Move backward to the last entry whose key is at or before `probe`.
    /// Never moves forward.
    pub fn seek_back(&mut self, probe: &[u8]) -> Result<()> {
        self.start_back()?;
        if self.current().is_none_or(|(k, _)| k <= probe) {
            return Ok(());
        }
        // the last block starting at or before the probe holds the entry,
        // or, if all of it is past the probe, the block before does
        let Some(target) = self
            .blocks
            .partition_point(|b| &*b.sep <= probe)
            .checked_sub(1)
        else {
            self.cur = None;
            return Ok(());
        };
        if target < self.bi {
            self.load_back(Some(target))?;
        }
        while self.current().is_some_and(|(k, _)| k > probe) {
            self.retreat()?;
        }
        Ok(())
    }

    /// Make entry `ei` of the block loaded for walking backward current.
    fn set_back(&mut self, ei: usize) {
        let (key, value, next) = self.entries[ei].clone();
        self.ei = ei;
        self.key.clear();
        self.key.extend_from_slice(&self.keys[key]);
        self.cur = Some((value, next));
        self.at = usize::MAX;
    }

    /// Read block `bi`: its bytes and where its entries end.
    fn open_block(&mut self, bi: usize) -> Result<()> {
        let handle = &self.blocks[bi];
        let table: &'a Table = self.table;
        let block = table.block(handle, self.cache)?;
        let (end, restarts) = block_layout(&block).map_err(|o| self.table.bad_entry(handle, o))?;
        self.block = Some(block);
        self.end = end;
        self.restarts = restarts;
        Ok(())
    }

    /// Load block `bi` and position at its last entry, moving to earlier
    /// blocks if it is empty; with `None`, there is nothing before.
    fn load_back(&mut self, mut bi: Option<usize>) -> Result<()> {
        self.cur = None;
        self.block = None;
        while let Some(i) = bi {
            self.bi = i;
            self.open_block(i)?;
            let block = self.block.as_deref().expect("just opened");
            // keys build on the ones before them, so the block is read
            // from its start and every key kept
            self.entries.clear();
            self.keys.clear();
            self.key.clear();
            let mut at = 0;
            while let Some(e) = entry_at(block, self.end, at)
                .ok()
                .filter(|e| e.as_ref().is_none_or(|e| e.shared <= self.key.len()))
                .ok_or_else(|| self.table.bad_entry(&self.blocks[i], at))?
            {
                self.key.truncate(e.shared);
                self.key.extend_from_slice(&block[e.suffix]);
                let start = self.keys.len();
                self.keys.extend_from_slice(&self.key);
                self.entries.push((start..self.keys.len(), e.value, e.next));
                at = e.next;
            }
            if let Some(last) = self.entries.len().checked_sub(1) {
                self.set_back(last);
                return Ok(());
            }
            bi = i.checked_sub(1);
        }
        Ok(())
    }

    /// Load block `bi` and position at its first entry, skipping to later
    /// blocks if it is empty.
    fn load(&mut self, bi: usize) -> Result<()> {
        self.bi = bi;
        self.cur = None;
        self.block = None;
        if bi < self.blocks.len() {
            self.open_block(bi)?;
            self.key.clear();
            self.read_from(0)?;
        }
        Ok(())
    }

    /// Read the entry at `at` in the loaded block, or move to the next
    /// block. The key held must be that of the entry before, or empty at
    /// a restart.
    fn read_from(&mut self, at: usize) -> Result<()> {
        let Some(block) = self.block.as_deref() else {
            return Ok(());
        };
        match entry_at(block, self.end, at) {
            Ok(Some(e)) if e.shared <= self.key.len() => {
                self.key.truncate(e.shared);
                self.key.extend_from_slice(&block[e.suffix]);
                self.cur = Some((e.value, e.next));
                self.at = at;
                Ok(())
            }
            Ok(None) => self.load(self.bi + 1),
            Ok(Some(_)) => Err(self.table.bad_entry(&self.blocks[self.bi], at)),
            Err(o) => Err(self.table.bad_entry(&self.blocks[self.bi], o)),
        }
    }
}

/// What a [`Clock`] holds things by: the table they are of, and where.
pub(crate) trait Place: Copy + Eq + std::hash::Hash + Send + Sync {
    /// The number of the table this is a place in.
    fn table(&self) -> u64;
}

/// A block: its table's number and its offset there.
impl Place for (u64, u64) {
    fn table(&self) -> u64 {
        self.0
    }
}

/// A value in a table: the table's number, its block's offset, and where
/// in the block's entries the value begins. `lens` is zero for the value
/// as it is stored, and otherwise names what a reader made of it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct RowPlace {
    table: u64,
    block: u64,
    at: u32,
    pub(crate) lens: u32,
}

impl Place for RowPlace {
    fn table(&self) -> u64 {
        self.table
    }
}

/// What tables hold, kept by where it is and bounded by total bytes.
///
/// The values are in one lock-free map, so a hit takes no lock and
/// writes nothing another reader's hit reads, but the value's own
/// reference count and, the first time, its flag. Eviction is CLOCK,
/// kept apart from the map: values wait in arrival order, and one
/// reaching the front is dropped unless it was read since it arrived or
/// was last spared. A block read once, as a scan reads it, therefore
/// leaves before one that point reads keep returning to. The line is
/// split over shards by key, each with an equal part of the budget and
/// a lock that only misses take.
///
/// A value dropped from the map is freed once no reader can still be
/// looking at it, which may be a little after it stops being counted.
struct Clock<K, V> {
    map: papaya::HashMap<K, Cached<V>, Fixed>,
    shards: Box<[Shard<K>]>,
    /// What each shard may hold, in bytes.
    shard_capacity: usize,
}

/// A shard is not made smaller than this, so that a small cache keeps
/// its whole budget in one place and a large block does not fill a
/// shard by itself.
const MIN_SHARD_BYTES: usize = 4 << 20;
const MAX_SHARDS: usize = 64;

struct Cached<V> {
    value: V,
    /// What it counts for against the budget.
    bytes: usize,
    /// Read since it arrived or was last spared.
    used: AtomicBool,
}

/// Aligned so one shard's lock shares no cache line with the next's.
#[repr(align(128))]
struct Shard<K>(Mutex<Line<K>>);

/// The values of one shard: exactly those of its keys in the map.
struct Line<K> {
    used: usize,
    /// In arrival order, those spared moved to the back.
    line: VecDeque<K>,
}

impl<K: Place, V: Clone + Send + Sync> Clock<K, V> {
    fn new(capacity: usize) -> Self {
        let shards = (capacity / MIN_SHARD_BYTES).clamp(1, MAX_SHARDS);
        // a power of two, so a shard is picked by the hash's top bits
        let shards = 1 << shards.ilog2();
        let shard = || {
            Shard(Mutex::new(Line {
                used: 0,
                line: VecDeque::new(),
            }))
        };
        Clock {
            map: papaya::HashMap::with_hasher(Fixed),
            shards: (0..shards).map(|_| shard()).collect(),
            shard_capacity: capacity / shards,
        }
    }

    fn shard(&self, key: &K) -> MutexGuard<'_, Line<K>> {
        let bits = self.shards.len().trailing_zeros();
        // the shift is at least 58, since there are at most 64 shards
        let i = match bits {
            0 => 0,
            _ => Fixed.hash_one(key) >> (64 - bits),
        };
        // a shard is consistent between statements; a panic elsewhere
        // while holding its lock leaves nothing half-done
        let shard = &self.shards[i as usize];
        shard.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, key: &K) -> Option<V> {
        let map = self.map.pin();
        let cached = map.get(key)?;
        // write only on the first read of a value, so a hot one's flag
        // stays shared between cores
        if !cached.used.load(Relaxed) {
            cached.used.store(true, Relaxed);
        }
        Some(cached.value.clone())
    }

    /// Keep `value` at `key`, counting for `bytes`, in place of whatever
    /// was there. Returns how many values were dropped to make room.
    fn insert(&self, key: K, value: V, bytes: usize) -> u64 {
        let map = self.map.pin();
        // every change to the map is made under its key's shard, so the
        // shard's line and total stay in step with it
        let mut shard = self.shard(&key);
        let shard = &mut *shard;
        let cached = Cached {
            value,
            bytes,
            used: AtomicBool::new(false),
        };
        shard.used += bytes;
        match map.insert(key, cached) {
            // it keeps the place in line the earlier insert took
            Some(old) => shard.used -= old.bytes,
            None => shard.line.push_back(key),
        }
        let mut evicted = 0;
        while shard.used > self.shard_capacity {
            let Some(front) = shard.line.pop_front() else {
                break;
            };
            let cached = map.get(&front).expect("the line names cached values");
            if cached.used.swap(false, Relaxed) {
                shard.line.push_back(front);
            } else {
                shard.used -= cached.bytes;
                map.remove(&front);
                evicted += 1;
            }
        }
        evicted
    }

    /// Drop everything of table `number`.
    fn forget(&self, number: u64) {
        let map = self.map.pin();
        for shard in &self.shards {
            let mut shard = shard.0.lock().unwrap_or_else(PoisonError::into_inner);
            let shard = &mut *shard;
            let mut freed = 0;
            shard.line.retain(|key| {
                let keep = key.table() != number;
                if !keep {
                    let gone = map.remove(key).expect("the line names cached values");
                    freed += gone.bytes;
                }
                keep
            });
            shard.used -= freed;
        }
    }

    /// Bytes currently held.
    fn used(&self) -> usize {
        let used = |s: &Shard<K>| s.0.lock().unwrap_or_else(PoisonError::into_inner).used;
        self.shards.iter().map(used).sum()
    }
}

/// A decoded value, as whatever type its keyspace holds.
pub(crate) type Row = Arc<dyn std::any::Any + Send + Sync>;

/// What a store keeps of its tables in memory to save reading them
/// again, each in a [`Clock`] of its own with its own budget:
///
/// - verified data blocks, as they are before compression, for the
///   tables that are not served from a mapping;
/// - decoded values, for readers that
///   [share](crate::store::Snapshot::get_shared) them: a wide value read
///   again and again is decoded once.
///
/// Both are kept by where in a table they are, and a table is never
/// changed, so nothing here is ever out of date: it is dropped when it
/// is not read, or when its table goes.
pub(crate) struct BlockCache {
    blocks: Clock<(u64, u64), Arc<[u8]>>,
    rows: Clock<RowPlace, Row>,
    /// Whether rows are kept at all.
    keep_rows: bool,
    counters: Box<[Counters]>,
}

/// One thread's counts, or a few threads': each thread adds to the set
/// it was dealt, so that counting a hit does not make readers share a
/// cache line.
#[repr(align(128))]
#[derive(Default)]
struct Counters {
    hits: AtomicU64,
    misses: AtomicU64,
    /// Block reads that went to a mapping, not to the cache at all.
    mapped: AtomicU64,
    /// Point reads a filter answered.
    filtered: AtomicU64,
    /// Scans of a group that skipped a table for its filter.
    filtered_scans: AtomicU64,
    evictions: AtomicU64,
    probes: AtomicU64,
    probe_misses: AtomicU64,
    row_hits: AtomicU64,
    row_misses: AtomicU64,
}

const COUNTER_SETS: usize = 64;

/// The counter set this thread adds to.
fn counter_set() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SET: usize = NEXT.fetch_add(1, Relaxed) % COUNTER_SETS;
    }
    SET.with(|s| *s)
}

impl BlockCache {
    /// A cache of `capacity` bytes of blocks and no rows.
    #[cfg(test)]
    pub fn new(capacity: usize) -> Self {
        Self::with_rows(capacity, 0)
    }

    /// A cache of `capacity` bytes of blocks and `rows` bytes of decoded
    /// values.
    pub fn with_rows(capacity: usize, rows: usize) -> Self {
        BlockCache {
            blocks: Clock::new(capacity),
            rows: Clock::new(rows),
            keep_rows: rows > 0,
            counters: (0..COUNTER_SETS).map(|_| Counters::default()).collect(),
        }
    }

    fn counters(&self) -> &Counters {
        &self.counters[counter_set()]
    }

    fn get_or_load(
        &self,
        key: (u64, u64),
        load: impl FnOnce() -> Result<Arc<[u8]>>,
    ) -> Result<Arc<[u8]>> {
        if let Some(block) = self.blocks.get(&key) {
            self.counters().hits.fetch_add(1, Relaxed);
            return Ok(block);
        }
        // read with no lock held; a racing reader may load the same
        // block, and the later insert simply replaces the earlier one
        let block = load()?;
        self.counters().misses.fetch_add(1, Relaxed);
        let evicted = self.blocks.insert(key, block.clone(), block.len());
        self.counters().evictions.fetch_add(evicted, Relaxed);
        Ok(block)
    }

    /// The decoded value kept for `place`, if there is one.
    pub fn row(&self, place: RowPlace) -> Option<Row> {
        if !self.keep_rows {
            return None;
        }
        let row = self.rows.get(&place);
        let counters = self.counters();
        match row {
            Some(_) => counters.row_hits.fetch_add(1, Relaxed),
            None => counters.row_misses.fetch_add(1, Relaxed),
        };
        row
    }

    /// Keep `row`, the decoded value at `place`, counting for `bytes`.
    pub fn keep_row(&self, place: RowPlace, row: Row, bytes: usize) {
        if self.keep_rows {
            self.rows.insert(place, row, bytes);
        }
    }

    /// Count a scan of one group that a table's filter kept out of it.
    pub fn filtered_scan(&self) {
        self.counters().filtered_scans.fetch_add(1, Relaxed);
    }

    /// Count a point read that searched a block, and whether the block
    /// held what it looked for.
    fn probed(&self, found: bool) {
        let counters = self.counters();
        counters.probes.fetch_add(1, Relaxed);
        if !found {
            counters.probe_misses.fetch_add(1, Relaxed);
        }
    }

    /// Drop everything kept of table `number`, which no longer exists.
    pub fn forget(&self, number: u64) {
        self.blocks.forget(number);
        self.rows.forget(number);
    }

    /// Drop the blocks kept of table `number`, which is now served from
    /// a mapping. Its decoded values are as good as they were.
    pub fn forget_blocks(&self, number: u64) {
        self.blocks.forget(number);
    }

    /// Bytes of blocks currently cached.
    pub fn used(&self) -> usize {
        self.blocks.used()
    }

    /// Bytes of decoded values currently kept, as estimated.
    pub fn rows_used(&self) -> usize {
        self.rows.used()
    }

    pub fn read_stats(&self) -> ReadStats {
        let sum =
            |f: fn(&Counters) -> &AtomicU64| self.counters.iter().map(|c| f(c).load(Relaxed)).sum();
        ReadStats {
            cache_hits: sum(|c| &c.hits),
            cache_misses: sum(|c| &c.misses),
            mapped_reads: sum(|c| &c.mapped),
            filtered_probes: sum(|c| &c.filtered),
            filtered_scans: sum(|c| &c.filtered_scans),
            cache_evictions: sum(|c| &c.evictions),
            table_probes: sum(|c| &c.probes),
            table_probe_misses: sum(|c| &c.probe_misses),
            row_hits: sum(|c| &c.row_hits),
            row_misses: sum(|c| &c.row_misses),
        }
    }

    /// (bytes cached, blocks read from disk so far)
    #[cfg(test)]
    pub fn stats(&self) -> (usize, u64) {
        (self.used(), self.read_stats().cache_misses)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("bogkit-table-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn key(i: u32) -> [u8; 4] {
        i.to_be_bytes()
    }

    /// Keyspace 1 holds even keys 0..2000 over many blocks; keyspace 5 one key.
    fn build(path: &Path) {
        let mut b = TableBuilder::create(path, DEFAULT_BLOCK_SIZE).unwrap();
        b.begin_keyspace(1).unwrap();
        for i in (0..2000).step_by(2) {
            b.push(&key(i), Some(&[1, i as u8])).unwrap();
        }
        b.begin_keyspace(5).unwrap();
        b.push(&key(7), None).unwrap();
        b.finish(42).unwrap();
    }

    #[test]
    fn finds_every_key_and_nothing_else() {
        let path = tmp("find");
        build(&path);
        let t = Table::open(&path, 1).unwrap();
        let cache = BlockCache::new(1 << 20);
        assert_eq!(t.epoch(), 42);
        assert!(t.index[&1].blocks.len() > 1, "spans several blocks");

        let get = |ks, k| {
            t.get(ks, &key(k), &cache)
                .unwrap()
                .map(|(b, r)| r.map(|r| b[r].to_vec()))
        };
        for i in 0..2000 {
            let want = (i % 2 == 0).then(|| Some(vec![1, i as u8]));
            assert_eq!(get(1, i), want, "key {i}");
        }
        assert_eq!(get(1, 5000), None, "past the end");
        assert_eq!(get(5, 7), Some(None), "tombstone is a hit");
        assert_eq!(get(5, 6), None, "before the first key");
        assert_eq!(get(9, 0), None, "unknown keyspace");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cursor_walks_and_seeks_across_blocks() {
        let path = tmp("cursor");
        build(&path);
        let t = Table::open(&path, 1).unwrap();
        let cache = BlockCache::new(1 << 20);

        let mut c = t.cursor(1, Some(&cache));
        c.start().unwrap();
        let mut n = 0;
        while let Some((k, _)) = c.current() {
            assert_eq!(k, key(n * 2));
            n += 1;
            c.advance().unwrap();
        }
        assert_eq!(n, 1000);

        let mut c = t.cursor(1, None);
        c.seek(&key(501)).unwrap();
        assert_eq!(c.current().unwrap().0, key(502), "next key at or past");
        c.seek(&key(1700)).unwrap();
        assert_eq!(c.current().unwrap().0, key(1700), "skips blocks");
        c.seek(&key(10)).unwrap();
        assert_eq!(c.current().unwrap().0, key(1700), "never moves back");
        c.seek(&key(9999)).unwrap();
        assert!(c.current().is_none());

        let mut empty = t.cursor(9, Some(&cache));
        empty.seek(&key(0)).unwrap();
        assert!(empty.current().is_none());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cache_serves_repeat_reads_stays_in_budget_and_forgets() {
        let path = tmp("cache");
        build(&path);
        let t = Table::open(&path, 1).unwrap();

        let cache = BlockCache::new(1 << 20);
        t.get(1, &key(0), &cache).unwrap();
        t.get(1, &key(2), &cache).unwrap();
        assert_eq!(cache.stats().1, 1, "same block: one disk read");
        cache.forget(1);
        assert_eq!(cache.used(), 0);

        let small = BlockCache::new(DEFAULT_BLOCK_SIZE * 2);
        for i in (0..2000).step_by(2) {
            assert!(t.get(1, &key(i), &small).unwrap().is_some());
            assert!(small.stats().0 <= DEFAULT_BLOCK_SIZE * 2);
        }
        std::fs::remove_file(&path).unwrap();
    }

    fn block(len: usize) -> Arc<[u8]> {
        vec![0u8; len].into()
    }

    /// Read block `i` of table 1, 100 bytes long; whether it was cached.
    fn touch(cache: &BlockCache, i: u64) -> bool {
        let mut hit = true;
        let load = || {
            hit = false;
            Ok(block(100))
        };
        cache.get_or_load((1, i), load).unwrap();
        hit
    }

    #[test]
    fn blocks_read_again_outlive_blocks_read_once() {
        // room for ten blocks, in one shard
        let cache = BlockCache::new(1000);
        assert!(!touch(&cache, 0));
        assert!(!touch(&cache, 1));
        assert!(touch(&cache, 0), "read again: spared once");
        // a scan of blocks nothing returns to, longer than the room left
        for i in 100..112 {
            assert!(!touch(&cache, i));
            assert!(cache.used() <= 1000);
        }
        assert!(touch(&cache, 0), "outlived the scan");
        assert!(!touch(&cache, 1), "read once: evicted by it");
        // spared once per read, not for ever: a lap of the cache later
        // it is gone
        for i in 200..230 {
            touch(&cache, i);
        }
        assert!(!touch(&cache, 0));

        let stats = cache.read_stats();
        assert_eq!(stats.cache_hits, 2);
        assert_eq!(stats.cache_misses, 2 + 12 + 1 + 30 + 1);
        assert_eq!(stats.cache_misses - stats.cache_evictions, 10, "full");
    }

    #[test]
    fn a_large_cache_is_sharded_and_stays_in_budget_under_threads() {
        let capacity = 64 << 20;
        let cache = BlockCache::new(capacity);
        assert_eq!(cache.blocks.shards.len(), 16);
        assert_eq!(BlockCache::new(1 << 40).blocks.shards.len(), MAX_SHARDS);
        assert_eq!(BlockCache::new(0).blocks.shards.len(), 1);

        // four times the budget, read by eight threads at once
        let blocks = (4 * capacity / (64 << 10)) as u64;
        std::thread::scope(|s| {
            for t in 0..8u64 {
                let cache = &cache;
                s.spawn(move || {
                    for i in 0..blocks {
                        let key = (t % 2, (i * 7 + t) % blocks);
                        let got = cache.get_or_load(key, || Ok(block(64 << 10))).unwrap();
                        assert_eq!(got.len(), 64 << 10);
                    }
                });
            }
        });
        assert!(cache.used() <= capacity);
        let stats = cache.read_stats();
        assert_eq!(stats.cache_hits + stats.cache_misses, 8 * blocks);
        assert!(stats.cache_evictions > 0);

        cache.forget(0);
        cache.forget(1);
        assert_eq!(cache.used(), 0);
        assert!(cache.blocks.map.pin().is_empty());
    }

    #[test]
    fn point_reads_count_the_blocks_they_search_in_vain() {
        let path = tmp("probes");
        build(&path);
        let t = Table::open(&path, 1).unwrap();
        let cache = BlockCache::new(1 << 20);
        assert!(t.get(1, &key(10), &cache).unwrap().is_some());
        // odd keys are absent, but fall inside a block: the filter
        // answers for nearly all of them, and the rest read the block
        for i in (1..2000).step_by(2) {
            assert!(t.get(1, &key(i), &cache).unwrap().is_none());
        }
        // no such keyspace: nothing is asked
        assert!(t.get(3, &key(10), &cache).unwrap().is_none());
        let stats = cache.read_stats();
        let misses = stats.table_probe_misses;
        assert!((1..30).contains(&misses), "{misses}");
        assert_eq!(stats.table_probes, 1 + misses);
        assert_eq!(stats.filtered_probes, 1000 - misses);
        assert_eq!(stats.cache_hits + stats.cache_misses, 1 + misses);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn index_frames_round_trip_and_damage_is_caught() {
        let path = tmp("frames");
        let mut b = TableBuilder::create(&path, DEFAULT_BLOCK_SIZE).unwrap();
        b.begin_keyspace(1).unwrap();
        for i in 0..300 {
            b.push(&key(i), Some(&[1, i as u8])).unwrap();
        }
        b.index_frame(1, "zone", b"zone frame").unwrap();
        b.index_frame(1, "other", b"").unwrap();
        b.begin_keyspace(2).unwrap();
        b.push(&key(0), None).unwrap();
        b.finish(9).unwrap();

        let t = Table::open(&path, 1).unwrap();
        assert_eq!(
            t.aux_frame(1, "zone").unwrap().as_deref(),
            Some(&b"zone frame"[..])
        );
        assert_eq!(t.aux_frame(1, "other").unwrap().as_deref(), Some(&b""[..]));
        assert_eq!(t.aux_frame(2, "zone").unwrap(), None);
        // the frames sit between blocks without disturbing them
        let mut c = t.cursor(1, None);
        c.start().unwrap();
        let mut n = 0;
        while c.current().is_some() {
            n += 1;
            c.advance().unwrap();
        }
        assert_eq!(n, 300);
        let cache = BlockCache::new(1 << 20);
        assert!(t.get(2, &key(0), &cache).unwrap().is_some());

        let mut bytes = std::fs::read(&path).unwrap();
        let at = bytes.windows(10).position(|w| w == b"zone frame").unwrap();
        bytes[at] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        let t = Table::open(&path, 1).unwrap();
        assert!(matches!(t.aux_frame(1, "zone"), Err(Error::Corrupt { .. })));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn damage_is_caught_at_open_or_at_read() {
        let path = tmp("damage");
        build(&path);
        let good = std::fs::read(&path).unwrap();

        // a flipped data byte fails only the reads of that block
        let mut bytes = good.clone();
        bytes[MAGIC.len() + 10] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        let t = Table::open(&path, 1).unwrap();
        let cache = BlockCache::new(1 << 20);
        assert!(matches!(
            t.get(1, &key(0), &cache),
            Err(Error::Corrupt { .. })
        ));
        let mut c = t.cursor(1, None);
        assert!(matches!(c.start(), Err(Error::Corrupt { .. })));
        assert!(t.get(1, &key(1998), &cache).unwrap().is_some());

        // a flipped index byte fails the open
        let mut bytes = good.clone();
        let at = bytes.len() - FOOTER - 3;
        bytes[at] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(Table::open(&path, 1), Err(Error::Corrupt { .. })));
        std::fs::remove_file(&path).unwrap();
    }

    /// Rows whose keys share long prefixes and differ in length, as a
    /// group's do, with tombstones and empty values among them.
    fn grouped_rows() -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        let mut rows = Vec::new();
        for group in 0..40u32 {
            let prefix = format!("group-{group:04}/").into_bytes();
            // a key that is a prefix of the ones after it
            rows.push((prefix.clone(), Some(Vec::new())));
            for member in 0..(group * 7 % 90) {
                let mut key = prefix.clone();
                key.extend(format!("{member:03}").bytes());
                key.extend(std::iter::repeat_n(b'x', (member % 5) as usize * 30));
                let value = match member % 4 {
                    0 => None,
                    1 => Some(Vec::new()),
                    _ => Some(vec![member as u8; (member % 11) as usize]),
                };
                rows.push((key, value));
            }
        }
        rows.sort();
        rows
    }

    #[test]
    fn keys_sharing_prefixes_read_back_whole_in_both_directions() {
        // small blocks, so restarts and block boundaries fall everywhere
        for block_size in [64, 300, DEFAULT_BLOCK_SIZE] {
            let path = tmp(&format!("prefix-{block_size}"));
            let rows = grouped_rows();
            let mut b = TableBuilder::create(&path, block_size).unwrap();
            b.begin_keyspace(3).unwrap();
            for (k, v) in &rows {
                b.push(k, v.as_deref()).unwrap();
            }
            b.finish(1).unwrap();
            let t = Table::open(&path, 1).unwrap();
            let cache = BlockCache::new(1 << 20);

            // point reads: every key, and keys that are not there
            for (k, v) in &rows {
                let got = t
                    .get(3, k, &cache)
                    .unwrap()
                    .map(|(b, r)| r.map(|r| b[r].to_vec()));
                assert_eq!(
                    got.as_ref(),
                    Some(v),
                    "key {:?}",
                    String::from_utf8_lossy(k)
                );
                let mut absent = k.clone();
                absent.push(0);
                if rows
                    .binary_search_by(|(other, _)| other.cmp(&absent))
                    .is_err()
                {
                    assert!(t.get(3, &absent, &cache).unwrap().is_none());
                }
            }
            assert!(t.get(3, b"", &cache).unwrap().is_none(), "before every key");
            assert!(
                t.get(3, b"zzz", &cache).unwrap().is_none(),
                "past every key"
            );

            let row = |c: &TableCursor| {
                c.current()
                    .map(|(k, v)| (k.to_vec(), v.map(<[u8]>::to_vec)))
            };

            // forward
            let mut c = t.cursor(3, Some(&cache));
            c.start().unwrap();
            let mut forward = Vec::new();
            while let Some(r) = row(&c) {
                forward.push(r);
                c.advance().unwrap();
            }
            assert_eq!(forward, rows);

            // backward
            let mut c = t.cursor(3, Some(&cache));
            c.start_back().unwrap();
            let mut backward = Vec::new();
            while let Some(r) = row(&c) {
                backward.push(r);
                c.retreat().unwrap();
            }
            backward.reverse();
            assert_eq!(backward, rows);

            // seeks, from the start and from wherever the last one left
            // the cursor, to keys present and absent
            let mut walking = t.cursor(3, Some(&cache));
            for (i, (k, _)) in rows.iter().enumerate().step_by(7) {
                let mut probe = k.clone();
                let want = if i % 2 == 0 {
                    i
                } else {
                    probe.push(0);
                    rows.partition_point(|(other, _)| other < &probe)
                };
                let mut fresh = t.cursor(3, Some(&cache));
                fresh.seek(&probe).unwrap();
                walking.seek(&probe).unwrap();
                assert_eq!(row(&fresh), rows.get(want).cloned(), "fresh seek {i}");
                assert_eq!(row(&walking), rows.get(want).cloned(), "walking seek {i}");

                let mut back = t.cursor(3, Some(&cache));
                back.seek_back(&probe).unwrap();
                let want_back = rows.partition_point(|(other, _)| other <= &probe);
                assert_eq!(
                    row(&back),
                    want_back.checked_sub(1).map(|i| rows[i].clone()),
                    "seek back {i}"
                );
            }
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn the_index_keeps_short_separators_and_what_each_keyspace_holds() {
        let path = tmp("separators");
        let rows = grouped_rows();
        let mut b = TableBuilder::create(&path, 256).unwrap();
        b.begin_keyspace(3).unwrap();
        for (k, v) in &rows {
            b.push(k, v.as_deref()).unwrap();
        }
        b.begin_keyspace(4).unwrap();
        b.push(b"only", Some(b"one")).unwrap();
        b.finish(1).unwrap();
        let t = Table::open(&path, 1).unwrap();
        let cache = BlockCache::new(1 << 20);

        let values = rows.iter().flat_map(|(_, v)| v);
        assert_eq!(
            t.totals(3),
            RunTotals {
                entries: rows.len() as u64,
                tombstones: rows.iter().filter(|(_, v)| v.is_none()).count() as u64,
                key_bytes: rows.iter().map(|(k, _)| k.len() as u64).sum(),
                value_bytes: values.map(|v| v.len() as u64).sum(),
                block_bytes: t.totals(3).block_bytes,
            }
        );
        // blocks are most of a table and cost a little more than they hold
        let held = t.totals(3).block_bytes + t.totals(4).block_bytes;
        assert!(held < t.size() && held > t.size() / 2, "{held}");
        let only = RunTotals {
            entries: 1,
            tombstones: 0,
            key_bytes: 4,
            value_bytes: 3,
            // three varints, the key, the value, a restart, the count
            // of restarts and the checksum
            block_bytes: 3 + 4 + 3 + 4 + 4 + 4,
        };
        assert_eq!(t.totals(4), only);
        assert_eq!(t.totals(9), RunTotals::default());

        // the first separator is the first key; each one after is as much
        // of its block's first key as tells it from the key before
        let blocks = &t.index[&3].blocks;
        assert!(blocks.len() > 4, "{}", blocks.len());
        assert_eq!(&*blocks[0].sep, &rows[0].0[..]);
        let block_of = |k: &[u8]| blocks.partition_point(|b| &*b.sep <= k) - 1;
        let mut shortened = 0;
        for pair in rows.windows(2) {
            let (before, first) = (&pair[0].0, &pair[1].0);
            let bi = block_of(first);
            if block_of(before) == bi {
                continue;
            }
            let sep = &*blocks[bi].sep;
            assert!(&before[..] < sep && sep <= &first[..]);
            assert_eq!(sep.len(), shared_prefix(before, first) + 1);
            if sep == &first[..] {
                continue;
            }
            shortened += 1;
            // a separator that is no key: nothing is there, the key after
            // it is the block's first and the key before it ends the last
            assert!(t.get(3, sep, &cache).unwrap().is_none());
            let mut c = t.cursor(3, Some(&cache));
            c.seek(sep).unwrap();
            assert_eq!(c.current().unwrap().0, &first[..]);
            let mut c = t.cursor(3, Some(&cache));
            c.seek_back(sep).unwrap();
            assert_eq!(c.current().unwrap().0, &before[..]);
        }
        assert!(shortened > 2, "{shortened}");
        for (k, v) in &rows {
            let (block, range) = t.get(3, k, &cache).unwrap().expect("present");
            assert_eq!(range.map(|r| &block[r]), v.as_deref());
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn shared_prefixes_and_short_headers_make_a_smaller_table() {
        let path = tmp("smaller");
        // forty groups of two hundred members, each with a count: the
        // shape of a group view's state
        let mut rows = Vec::new();
        for group in 0..40u32 {
            for member in 0..200u32 {
                let key = format!("group-{group:04}/{member:03}").into_bytes();
                rows.push((key, Some(1u64.to_be_bytes().to_vec())));
            }
        }
        let mut b = TableBuilder::create(&path, DEFAULT_BLOCK_SIZE).unwrap();
        b.begin_keyspace(3).unwrap();
        for (k, v) in &rows {
            b.push(k, v.as_deref()).unwrap();
        }
        b.finish(1).unwrap();
        let t = Table::open(&path, 1).unwrap();
        // what the entries cost with whole keys and two `u32` lengths
        let plain: usize = rows
            .iter()
            .map(|(k, v)| 8 + k.len() + 1 + v.as_ref().map_or(0, Vec::len))
            .sum();
        assert!(
            (t.size() as usize) < plain / 2,
            "{} bytes on disk against {plain} unshared",
            t.size()
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_mapped_table_reads_as_a_cached_one_and_checks_each_block_once() {
        let path = tmp("mapped");
        build(&path);
        let t = Table::open(&path, 1).unwrap();
        let cache = BlockCache::new(1 << 20);
        let value = |t: &Table, i: u32| {
            let found = t.get(1, &key(i), &cache).unwrap();
            found.map(|(block, range)| range.map(|r| block[r].to_vec()))
        };
        let walk = |t: &Table| {
            let mut c = t.cursor(1, Some(&cache));
            c.start().unwrap();
            let mut keys = Vec::new();
            while let Some((k, _)) = c.current() {
                keys.push(k.to_vec());
                c.advance().unwrap();
            }
            keys
        };
        let cached: Vec<_> = (0..2001).map(|i| value(&t, i)).collect();
        let cached_walk = walk(&t);
        let before = cache.read_stats();
        assert!(before.cache_misses > 1 && before.mapped_reads == 0);

        t.set_mapped(true).unwrap();
        assert!(t.is_mapped());
        let mapped: Vec<_> = (0..2001).map(|i| value(&t, i)).collect();
        assert_eq!(mapped, cached);
        assert_eq!(walk(&t), cached_walk);
        let after = cache.read_stats();
        assert_eq!(
            (after.cache_hits, after.cache_misses),
            (before.cache_hits, before.cache_misses),
            "the cache is not asked"
        );
        assert!(after.mapped_reads >= 1000);
        // a block held from the mapping outlives the table's being mapped
        let (held, range) = t.get(1, &key(0), &cache).unwrap().unwrap();
        t.set_mapped(false).unwrap();
        assert_eq!(&held[range.unwrap()], &[1, 0]);
        assert_eq!(value(&t, 4), Some(Some(vec![1, 4])));
        assert_eq!(cache.read_stats().mapped_reads, after.mapped_reads + 1);
        // and it can be mapped again
        t.set_mapped(true).unwrap();
        assert_eq!(value(&t, 4), Some(Some(vec![1, 4])));
        drop(held);
        drop(t);

        // damage is caught at the first touch of the block it is in
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[MAGIC.len() + 10] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        let t = Table::open(&path, 1).unwrap();
        t.set_mapped(true).unwrap();
        assert!(matches!(
            t.get(1, &key(0), &cache),
            Err(Error::Corrupt { .. })
        ));
        assert!(matches!(
            t.get(1, &key(0), &cache),
            Err(Error::Corrupt { .. })
        ));
        assert!(t.get(1, &key(1998), &cache).unwrap().is_some());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn compressed_blocks_read_back_and_only_what_shrinks_is_compressed() {
        let path = tmp("packed");
        let text = |i: u32| format!("the value of row {i:06}, as rows go").into_bytes();
        let noise = |i: u32| -> Vec<u8> {
            let word = |j: u32| crate::hash::stable(&[i.to_le_bytes(), j.to_le_bytes()].concat());
            (0..8).flat_map(|j| word(j).to_le_bytes()).collect()
        };
        let mut b = TableBuilder::create(&path, DEFAULT_BLOCK_SIZE).unwrap();
        // text compressed, text as it is, and noise that will not compress
        for (ks, compress) in [(1, true), (2, false), (3, true)] {
            b.begin_keyspace(ks).unwrap();
            b.compress(compress);
            for i in 0..2000 {
                let value = if ks == 3 { noise(i) } else { text(i) };
                b.push(&key(i), Some(&value)).unwrap();
            }
        }
        b.finish(1).unwrap();
        let t = Table::open(&path, 1).unwrap();
        let (packed, plain, noisy) = (t.totals(1), t.totals(2), t.totals(3));
        assert_eq!(packed.bytes(), plain.bytes());
        assert!(
            packed.block_bytes < plain.block_bytes / 2,
            "{packed:?} {plain:?}"
        );
        assert!(noisy.block_bytes > noisy.value_bytes);
        assert_eq!(t.plain_bytes(), plain.block_bytes + noisy.block_bytes);
        assert!(t.index[&1].blocks.iter().all(|b| b.packed()));
        assert!(t.index[&3].blocks.iter().all(|b| !b.packed()));

        let cache = BlockCache::new(1 << 20);
        let value = |ks: u64, i: u32| {
            let (block, range) = t.get(ks, &key(i), &cache).unwrap().unwrap();
            block[range.unwrap()].to_vec()
        };
        let walk = |cache: Option<&BlockCache>| {
            let mut c = t.cursor(1, cache);
            c.start().unwrap();
            let mut n = 0;
            while let Some((k, v)) = c.current() {
                assert_eq!((k, v), (&key(n)[..], Some(&text(n)[..])));
                n += 1;
                c.advance().unwrap();
            }
            let mut back = t.cursor(1, cache);
            back.start_back().unwrap();
            assert_eq!(back.current().unwrap().0, &key(1999)[..]);
            n
        };
        for i in 0..2000 {
            assert_eq!(value(1, i), text(i));
        }
        assert!(t.get(1, &key(2000), &cache).unwrap().is_none());
        // the cache holds blocks as they were before compression
        assert!(cache.used() as u64 > plain.block_bytes * 9 / 10);
        assert_eq!(walk(Some(&cache)), 2000);
        assert_eq!(walk(None), 2000, "straight from disk, as compaction reads");

        // mapped, the compressed blocks still come through the cache
        t.set_mapped(true).unwrap();
        let before = cache.read_stats();
        for i in 0..2000 {
            assert_eq!(value(1, i), text(i));
        }
        let after = cache.read_stats();
        assert_eq!(after.mapped_reads, before.mapped_reads);
        assert_eq!(after.cache_hits, before.cache_hits + 2000);
        for i in 0..2000 {
            assert_eq!(value(2, i), text(i));
            assert_eq!(value(3, i), noise(i));
        }
        let last = cache.read_stats();
        assert_eq!(last.mapped_reads, after.mapped_reads + 4000);
        assert_eq!(last.cache_misses, after.cache_misses);
        drop(t);

        // what does not decompress to its length is not a block
        let mut stored = Vec::new();
        let block = text(1).repeat(40);
        assert!(pack(&block, &mut stored));
        assert_eq!(unpack(&stored).as_deref(), Some(&block[..]));
        assert_eq!(unpack(&stored[..stored.len() - 1]), None);
        assert_eq!(unpack(&[]), None);
        stored[0] ^= 1;
        assert_eq!(unpack(&stored), None);
        let mut huge = Vec::new();
        varint::put(&mut huge, u64::MAX >> 1);
        assert_eq!(unpack(&huge), None);
        assert!(!pack(&noise(1), &mut stored));

        // damage to a compressed block is caught where it is read
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[MAGIC.len() + 10] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        let t = Table::open(&path, 1).unwrap();
        let cache = BlockCache::new(1 << 20);
        assert!(matches!(
            t.get(1, &key(0), &cache),
            Err(Error::Corrupt { .. })
        ));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn filters_answer_for_keys_and_groups_that_are_not_there() {
        let path = tmp("filters");
        // keyspace 1: even keys, over more blocks than one filter covers.
        // keyspace 2: groups named by two bytes, five members each, the
        // even groups only.
        let member = |g: u16, m: u16| [g.to_be_bytes(), m.to_be_bytes()].concat();
        let mut b = TableBuilder::create(&path, 32).unwrap();
        b.begin_keyspace(1).unwrap();
        for i in (0..20_000).step_by(2) {
            b.push(&key(i), Some(&[1, i as u8])).unwrap();
        }
        b.begin_keyspace(2).unwrap();
        b.group_by(|_| Some(2));
        for g in (0..6_000u16).step_by(2) {
            for m in 0..5 {
                b.push(&member(g, m), Some(&[m as u8])).unwrap();
            }
        }
        b.finish(1).unwrap();

        let t = Table::open(&path, 1).unwrap();
        assert!(t.blocks(1) > FILTER_BLOCKS && t.blocks(2) > FILTER_BLOCKS);
        assert_eq!(
            t.index[&1].filters.len(),
            t.blocks(1).div_ceil(FILTER_BLOCKS)
        );
        assert_eq!(t.filter_bytes(), 0, "none read yet");
        let cache = BlockCache::new(1 << 20);
        for i in (0..20_000).step_by(2) {
            assert!(t.get(1, &key(i), &cache).unwrap().is_some(), "{i}");
        }
        let found = cache.read_stats();
        assert_eq!((found.table_probes, found.filtered_probes), (10_000, 0));
        for i in (1..20_000).step_by(2) {
            assert!(t.get(1, &key(i), &cache).unwrap().is_none(), "{i}");
        }
        let missed = cache.read_stats();
        let read = missed.table_probes - found.table_probes;
        assert_eq!(missed.filtered_probes + read, 10_000);
        assert!(read < 100, "{read} absent keys read a block");
        // about nine bits for each of 10,000 keys
        let held = t.filter_bytes();
        assert!((10_000..16_000).contains(&held), "{held}");

        // a cursor asked for keys in order skips the same reads
        let c = t.cursor(1, Some(&cache));
        assert!(c.may_hold(&key(4), key_hash(&key(4))).unwrap());
        let odd = (1..20_000).step_by(2);
        let let_through = odd
            .filter(|&i| c.may_hold(&key(i), key_hash(&key(i))).unwrap())
            .count();
        assert_eq!(let_through as u64, read);

        // every group that is there is found, wherever its rows fall
        // among the filters, and few that are not
        let group = |g: u16| {
            let (lo, hi) = (member(g, 0), member(g, u16::MAX));
            t.may_hold_group(2, &g.to_be_bytes(), &lo, &hi)
        };
        assert!((0..6_000).step_by(2).all(group));
        let wrong = (1..6_000).step_by(2).filter(|&g| group(g)).count();
        assert!(wrong < 60, "{wrong} absent groups let through");
        assert!(!group(7_001), "past the last key");
        assert!(
            !t.may_hold_group(9, &[0, 0], &[0, 0], &[0, 1]),
            "no such keyspace"
        );
        drop(c);
        drop(t);

        // a damaged filter fails the read that asks it
        let mut bytes = std::fs::read(&path).unwrap();
        let t = Table::open(&path, 1).unwrap();
        let at = t.index[&1].filters[0].offset as usize;
        drop(t);
        bytes[at + 30] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        let t = Table::open(&path, 1).unwrap();
        assert!(matches!(
            t.get(1, &key(0), &cache),
            Err(Error::Corrupt { .. })
        ));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_damaged_block_is_an_error_not_a_panic() {
        // too short for a restart count, and a count the block cannot hold
        assert!(block_layout(&[1, 2]).is_err());
        assert!(block_layout(&[0, 0, 0, 232, 3, 0, 0]).is_err());

        // one entry, key "ab", value "c", and its restart
        let mut block = vec![0, 2, 2, b'a', b'b', b'c'];
        block.extend(0u32.to_le_bytes());
        block.extend(1u32.to_le_bytes());
        let (end, restarts) = block_layout(&block).unwrap();
        assert_eq!((end, restarts), (6, 1));
        assert_eq!(restart_before(&block, end, restarts, b"ab"), Ok(Some(0)));
        assert_eq!(restart_before(&block, end, restarts, b"aa"), Ok(None));

        // a key or value running past the entries, a varint that never
        // ends, a restart that shares bytes with nothing, and a restart
        // pointing outside the entries
        for (at, byte) in [(1, 9), (2, 40), (0, 0x80), (0, 1), (6, 77)] {
            let mut bad = block.clone();
            bad[at] = byte;
            let walked = entry_at(&bad, end, 0).map(|e| e.map(|e| e.next));
            let found = restart_before(&bad, end, restarts, b"ab");
            assert!(
                walked.is_err() || found.is_err(),
                "byte {at} set to {byte}: {walked:?} {found:?}"
            );
        }
    }
}
