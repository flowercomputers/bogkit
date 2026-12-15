//! The write-ahead log: framing, the write buffer and segments.

use super::{FORMAT, PathBuf, File, varint, checksum, Result, RangeBounds, IoContext, Write, Path, Manifest, Segment, OpenOptions, EncodedBuilder, RunIndex};

/// The most the WAL's write buffer keeps allocated once it is written
/// out.
pub(super) const WAL_BUFFER_RETAIN: usize = 1 << 20;

/// Opens a segment: a name and the [format](FORMAT) version.
pub(super) const WAL_MAGIC: [u8; 8] = [
    b'b',
    b'o',
    b'g',
    b'w',
    b'a',
    b'l',
    FORMAT as u8,
    (FORMAT >> 8) as u8,
];

pub(super) struct Wal {
    pub(super) path: PathBuf,
    pub(super) file: File,
    /// Make the next write fail, to test what a failed write does.
    #[cfg(test)]
    pub(super) fail_next_write: bool,
    pub(super) buffer: Vec<u8>,
    pub(super) size: usize,
}
impl Wal {
    /// Buffer one frame holding a whole transaction, so replay sees either
    /// all of a tx or none of it: `checksum u32 | epoch | len | payload`,
    /// the epoch and length being [varints](varint) and the checksum
    /// covering everything after it. `payload` writes straight into the
    /// buffer, so the tx is encoded once.
    pub(super) fn append_with(&mut self, epoch: u64, payload: impl FnOnce(&mut Vec<u8>)) {
        let start = self.buffer.len();
        self.buffer.extend([0u8; 4]);
        varint::put(&mut self.buffer, epoch);
        put_len_before(&mut self.buffer, payload);
        let sum = checksum(&self.buffer[start + 4..]);
        self.buffer[start..start + 4].copy_from_slice(&sum.to_le_bytes());
        self.size += self.buffer.len() - start;
    }

    pub(super) fn flush(&mut self, write: bool, sync: bool) -> Result<()> {
        #[cfg(test)]
        if write && std::mem::take(&mut self.fail_next_write) {
            return Err(std::io::Error::other("injected write failure"))
                .ctx("writing WAL", &self.path);
        }
        if write && !self.buffer.is_empty() {
            self.file
                .write_all(&self.buffer)
                .ctx("writing WAL", &self.path)?;
            self.buffer.clear();
            // one large tx should not leave its size allocated for good
            if self.buffer.capacity() > WAL_BUFFER_RETAIN {
                self.buffer = Vec::new();
            }
        }
        if sync {
            self.file.sync_data().ctx("syncing WAL", &self.path)?;
        }
        Ok(())
    }
}
/// Append what `body` writes, with its length as a [varint](varint) in
/// front. The length is only known afterwards, so the body moves over to
/// make room for it: a copy within the buffer, a byte or two along.
fn put_len_before<R>(out: &mut Vec<u8>, body: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    let at = out.len();
    let r = body(out);
    let (len, n) = varint::bytes((out.len() - at) as u64);
    out.splice(at..at, len[..n].iter().copied());
    r
}

/// Append one payload section, `keyspace u64 | len | body`, with the
/// body written by `body`.
pub(super) fn encode_section<R>(
    ks: u64,
    out: &mut Vec<u8>,
    body: impl FnOnce(&mut Vec<u8>) -> R,
) -> R {
    out.extend(ks.to_le_bytes());
    put_len_before(out, body)
}

/// Split one section off the front of a frame's payload: its keyspace,
/// its body and the bytes used.
pub(super) fn parse_section(payload: &[u8]) -> Result<(u64, &[u8], usize), &'static str> {
    if payload.len() < 8 {
        return Err("truncated section header");
    }
    let ks = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let mut at = 8;
    let len = varint::take(payload, payload.len(), &mut at).ok_or("truncated section header")?;
    let end = usize::try_from(len)
        .ok()
        .and_then(|len| at.checked_add(len))
        .filter(|&end| end <= payload.len())
        .ok_or("truncated section body")?;
    Ok((ks, &payload[at..end], end))
}

impl Drop for Wal {
    /// A clean shutdown hands buffered frames to the OS. It does not fsync:
    /// that is the policy's call.
    fn drop(&mut self) {
        // nowhere to report a failure; the next open replays what landed
        let _ = self.flush(true, false);
    }
}

/// Create the next WAL segment and list it in `m` as active. The file is
/// created before the manifest names it; the manifest write syncs the
/// directory entry.
pub(super) fn new_segment(dir: &Path, m: &mut Manifest) -> Result<Wal> {
    let seg = Segment {
        number: m.next_file,
        sealed: None,
    };
    let path = dir.join(seg.file_name());
    let file = OpenOptions::new()
        .append(true)
        .create_new(true)
        .open(&path)
        .ctx("creating WAL", &path)?;
    m.next_file += 1;
    m.segments.push(seg);
    Ok(Wal {
        path,
        file,
        #[cfg(test)]
        fail_next_write: false,
        // written with the first frame; a segment that never gets one
        // is empty, and replays as nothing
        buffer: WAL_MAGIC.to_vec(),
        size: WAL_MAGIC.len(),
    })
}

/// Split one frame off the front of `b`: `(epoch, payload, bytes used)`.
pub(super) fn parse_frame(b: &[u8]) -> Result<(u64, &[u8], usize), String> {
    let mut at = 4;
    let head = |at: &mut usize| varint::take(b, b.len(), at).ok_or("truncated frame header");
    let (epoch, len) = (head(&mut at)?, head(&mut at)?);
    let end = usize::try_from(len)
        .ok()
        .and_then(|len| at.checked_add(len))
        .filter(|&end| end <= b.len())
        .ok_or("truncated frame payload")?;
    if checksum(&b[4..end]) != u32::from_le_bytes(b[0..4].try_into().unwrap()) {
        return Err("frame checksum mismatch".into());
    }
    Ok((epoch, &b[at..end], end))
}

pub(super) enum FrameError {
    Unknown(u64),
    Decode(String),
}
