//! The store's error type.

use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::store::txn::OutOfMemory;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Everything that can go wrong in the store. Cheap to clone, so a failed
/// transaction can hand the same error to every later call.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Error {
    /// An I/O operation failed. `context` says what was being done to what.
    Io {
        context: String,
        source: Arc<io::Error>,
    },
    /// A file's contents are damaged somewhere a crash cannot explain.
    Corrupt {
        file: PathBuf,
        offset: u64,
        why: String,
    },
    /// Another open store holds this directory.
    Locked(PathBuf),
    /// The durability policy is invalid, or needs a directory.
    Policy(&'static str),
    /// A size option is out of range.
    InvalidOption(&'static str),
    /// The manifest could not be parsed.
    Manifest(String),
    /// The store was written in another version of the on-disk format
    /// than this build reads. There is no conversion: rebuild the store
    /// from its source, or open it with the build that wrote it.
    Format { found: u32, supported: u32 },
    /// A keyspace is registered with different types than it was written with.
    KeyspaceType {
        id: u64,
        recorded: (String, String),
        registered: (&'static str, &'static str),
    },
    /// A keyspace is registered with types that encode differently from
    /// those it was written with: a field added, removed, reordered or
    /// retyped. Carries the type names on each side, which may well be
    /// the same. See [`Layout`](crate::store::codec::Layout).
    KeyspaceLayout {
        id: u64,
        recorded: (String, String),
        registered: (&'static str, &'static str),
    },
    /// The store holds data for a keyspace that was not registered, and
    /// was opened with
    /// [`keep_unregistered`](crate::store::StoreBuilder::keep_unregistered),
    /// or holds it without a record of it.
    UnknownKeyspace(u64),
    /// A write transaction outgrew its memory limit and was killed.
    OutOfMemory(OutOfMemory),
    /// The application rejected a write transaction, typically from an
    /// operator enforcing a constraint. Carries the application's error;
    /// downcast it to recover the original.
    Rejected(Arc<dyn std::error::Error + Send + Sync>),
    /// An earlier failure left what is on disk uncertain, so the store
    /// refuses writes until it is reopened, which recovers from disk.
    Poisoned(Arc<Error>),
    /// Derived state was computed by a different graph, or a derived
    /// keyspace was added or dropped, and must be rebuilt, but the store
    /// was opened without a replay to rebuild it with.
    RebuildRequired,
    /// The maintenance thread panicked, so layers are no longer folded or
    /// tables compacted. Commits still work until there are too many
    /// layers; reopen the store to restart it.
    MaintenancePanicked,
    /// The transaction committed as `epoch`, but maintenance that ran
    /// after it failed. The commit stands; the next commit retries.
    AfterCommit { epoch: u64, source: Arc<Error> },
}

impl Error {
    /// An application error refusing a transaction: what a constraint
    /// returns, and what a write closure returns to abort with its own
    /// error. Recover it with [`rejected`](Self::rejected).
    pub fn reject(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        Error::Rejected(Arc::new(err))
    }

    /// The application error this is, if it is a rejection by an `E`.
    pub fn rejected<E: std::error::Error + 'static>(&self) -> Option<&E> {
        match self {
            Error::Rejected(e) => e.downcast_ref::<E>(),
            _ => None,
        }
    }

    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        Error::Io {
            context: context.into(),
            source: Arc::new(source),
        }
    }

    pub fn corrupt(file: &Path, offset: u64, why: impl Into<String>) -> Self {
        Error::Corrupt {
            file: file.to_path_buf(),
            offset,
            why: why.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Corrupt { file, offset, why } => {
                write!(f, "{} is corrupt at byte {offset}: {why}", file.display())
            }
            Self::Locked(dir) => write!(f, "{} is locked by another open store", dir.display()),
            Self::Policy(why) => write!(f, "durability policy: {why}"),
            Self::InvalidOption(why) => write!(f, "invalid option: {why}"),
            Self::Manifest(why) => write!(f, "bad manifest: {why}"),
            Self::Format { found, supported } => write!(
                f,
                "the store is in format {found}, and this build reads format {supported}"
            ),
            Self::KeyspaceType {
                id,
                recorded,
                registered,
            } => write!(
                f,
                "keyspace {id} was written as {recorded:?} but is registered as {registered:?}"
            ),
            Self::KeyspaceLayout {
                id,
                recorded,
                registered,
            } => write!(
                f,
                "keyspace {id}, registered as {registered:?}, was written as {recorded:?} \
                 under another layout: its rows no longer decode as these types"
            ),
            Self::UnknownKeyspace(id) => {
                write!(f, "the store holds keyspace {id}, which is not registered")
            }
            Self::OutOfMemory(oom) => oom.fmt(f),
            Self::Rejected(why) => write!(f, "transaction rejected: {why}"),
            Self::MaintenancePanicked => write!(f, "the maintenance thread panicked"),
            Self::RebuildRequired => write!(
                f,
                "derived state must be rebuilt for a changed graph; open with a replay"
            ),
            Self::Poisoned(cause) => write!(f, "store refuses writes until reopened: {cause}"),
            Self::AfterCommit { epoch, source } => {
                write!(
                    f,
                    "committed epoch {epoch}, but maintenance after it failed: {source}"
                )
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(&**source),
            Self::Poisoned(cause) => Some(&**cause),
            Self::AfterCommit { source, .. } => Some(&**source),
            Self::OutOfMemory(oom) => Some(oom),
            Self::Rejected(why) => Some(&**why),
            _ => None,
        }
    }
}

/// Attach what was being done, and to which file, to an I/O error.
pub trait IoContext<T> {
    fn ctx(self, doing: &str, path: &Path) -> Result<T>;
}

impl<T> IoContext<T> for io::Result<T> {
    fn ctx(self, doing: &str, path: &Path) -> Result<T> {
        self.map_err(|e| Error::io(format!("{doing} {}", path.display()), e))
    }
}
