//! A single node's filesystem: metadata in redb, data in the chunk store.
//!
//! Metadata records are versioned (first byte) so the format can grow, for
//! example to add an encryption envelope, without a redesign.

use crate::cache::{CacheStats, ChunkCache, DEFAULT_DECODED_BYTES, DecodedCache};
use crate::chunker;
use crate::chunkstore::{ChunkId, ChunkStore, Compression};
use crate::clock::Clock;
use crate::members::MemberId;
use crate::oplog::{Entry, Frontier, Hlc, Op, Snapshot};
use crate::ops::*;
use crate::wake::Waker;
use redb::{
    Database, Durability, ReadOnlyTable, ReadableDatabase, ReadableTable, Table, TableDefinition,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};

/// Files up to this size live inside their metadata record, with no chunk.
pub const INLINE_MAX: usize = 2048;
const NAME_MAX: usize = 255;
const RECORD_VERSION: u8 = 2;

const INODES: TableDefinition<u64, &[u8]> = TableDefinition::new("inodes");
const DIRENTS: TableDefinition<(u64, &str), u64> = TableDefinition::new("dirents");
/// Which of an object's names each directory entry shows: (parent, name) -> slot.
const NAMES: TableDefinition<(u64, &str), &[u8]> = TableDefinition::new("names");
const COUNTERS: TableDefinition<&str, u64> = TableDefinition::new("counters");
/// The operation log: (origin node, seq) -> encoded [`Entry`].
const LOG: TableDefinition<(u32, u64), &[u8]> = TableDefinition::new("log");
/// Next expected log seq per origin node.
const FRONTIER: TableDefinition<u32, u64> = TableDefinition::new("frontier");
/// Merge registers per object, derived from the log.
const OBJECTS: TableDefinition<u64, &[u8]> = TableDefinition::new("objects");
/// Unresolved conflict copies currently visible in the tree.
const CONFLICTS: TableDefinition<u64, &[u8]> = TableDefinition::new("conflicts");
/// First log seq still kept per origin; everything below was compacted away.
const LOGBASE: TableDefinition<u32, u64> = TableDefinition::new("logbase");
/// Chunks held here that no file references, and when GC first saw them so.
const ORPHANS: TableDefinition<&[u8], u64> = TableDefinition::new("orphans");
/// Earlier versions of objects, derived from the log: (object, the version's
/// stamp as wall, counter, node) -> the encoded version and what replaced it.
const HISTORY: TableDefinition<history::Key, &[u8]> = TableDefinition::new("history");
/// The state transfers this node has taken a chunk of, by encoded pin (see
/// [`LocalFs::apply_state_chunk`]).
const TRANSFERS: TableDefinition<&[u8], ()> = TableDefinition::new("transfers");

mod compact;
mod gc;
mod history;
mod keep;
mod merge;
mod pins;
mod replicas;
use replicas::Piece;
mod scrub;
mod usage;
mod wants;
mod writebuf;
pub use gc::GcReport;
pub use history::{parse_restore_point, restore_point};
pub use keep::KeepReport;
pub use merge::{CatchUp, ConflictCopy};
pub use writebuf::DEFAULT_WRITE_BUFFER;

#[derive(Debug, Clone)]
pub struct NodeConfig {
    /// The member id that stamps this node's log entries and inode numbers,
    /// until `join` assigns a real one.
    pub node: MemberId,
    /// The local user all files appear to belong to on this node.
    pub uid: u32,
    pub gid: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ChunkRef {
    pub id: ChunkId,
    pub len: u32,
}

/// What a file holds. Only the references travel in the operation log:
/// chunks are fetched from a peer when a read needs them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Content {
    /// File bytes, or the target of a symlink.
    Inline(Vec<u8>),
    Chunks(Vec<ChunkRef>),
}

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Inode {
    kind: FileKind,
    mode: u32,
    nlink: u32,
    size: u64,
    mtime: Nanos,
    ctime: Nanos,
    /// Parent directory (directories only; used to reject rename cycles).
    parent: Ino,
    content: Content,
    xattrs: BTreeMap<String, Vec<u8>>,
}

fn encode(inode: &Inode) -> Vec<u8> {
    let mut out = vec![RECORD_VERSION];
    out.extend(postcard::to_stdvec(inode).expect("inode serialises"));
    out
}

fn decode(raw: &[u8]) -> FsResult<Inode> {
    match raw.split_first() {
        Some((&RECORD_VERSION, rest)) => {
            postcard::from_bytes(rest).map_err(|e| FsError::Io(format!("bad inode record: {e}")))
        }
        _ => Err(FsError::Io("unknown inode record version".into())),
    }
}

/// Every origin's next sequence number, as this transaction sees the log.
fn read_frontier(t: &Tables<'_>) -> FsResult<Frontier> {
    let mut out = Frontier::new();
    for row in t.frontier.iter().map_err(db)? {
        let (k, v) = row.map_err(db)?;
        out.insert(MemberId(k.value()), v.value());
    }
    Ok(out)
}

fn db<E: std::fmt::Display>(e: E) -> FsError {
    FsError::Io(e.to_string())
}

pub(crate) struct Tables<'a> {
    inodes: Table<'a, u64, &'static [u8]>,
    dirents: Table<'a, (u64, &'static str), u64>,
    names: Table<'a, (u64, &'static str), &'static [u8]>,
    counters: Table<'a, &'static str, u64>,
    log: Table<'a, (u32, u64), &'static [u8]>,
    frontier: Table<'a, u32, u64>,
    objects: Table<'a, u64, &'static [u8]>,
    conflicts: Table<'a, u64, &'static [u8]>,
    orphans: Table<'a, &'static [u8], u64>,
    logbase: Table<'a, u32, u64>,
    history: Table<'a, history::Key, &'static [u8]>,
    transfers: Table<'a, &'static [u8], ()>,
}

impl Tables<'_> {
    fn inode(&self, ino: Ino) -> FsResult<Inode> {
        let g = self.inodes.get(ino).map_err(db)?.ok_or(FsError::NotFound)?;
        decode(g.value())
    }
    fn put(&mut self, ino: Ino, inode: &Inode) -> FsResult<()> {
        self.inodes
            .insert(ino, encode(inode).as_slice())
            .map_err(db)?;
        Ok(())
    }
    fn dir(&self, ino: Ino) -> FsResult<Inode> {
        let i = self.inode(ino)?;
        if i.kind == FileKind::Dir {
            Ok(i)
        } else {
            Err(FsError::NotDir)
        }
    }
    fn entry(&self, parent: Ino, name: &str) -> FsResult<Option<Ino>> {
        Ok(self
            .dirents
            .get((parent, name))
            .map_err(db)?
            .map(|g| g.value()))
    }
    fn is_empty_dir(&self, ino: Ino) -> FsResult<bool> {
        Ok(self
            .dirents
            .range((ino, "")..(ino + 1, ""))
            .map_err(db)?
            .next()
            .is_none())
    }
    /// Inode numbers are global: the allocating node's tag above a local counter.
    fn alloc_ino(&mut self, node: MemberId) -> FsResult<Ino> {
        let next = self
            .counters
            .get("next_ino")
            .map_err(db)?
            .map(|g| g.value())
            .unwrap_or(1);
        self.counters.insert("next_ino", next + 1).map_err(db)?;
        Ok((u64::from(node.0 + 1) << 40) | next)
    }
}

/// Anything that can look an inode up by number.
pub(crate) trait Inodes {
    fn inode(&self, ino: Ino) -> FsResult<Inode>;
}

impl Inodes for Tables<'_> {
    fn inode(&self, ino: Ino) -> FsResult<Inode> {
        Tables::inode(self, ino)
    }
}

/// A snapshot of the tree for operations that only read it. Taking one needs
/// neither the node lock nor the single write transaction, so reads run
/// alongside each other and alongside a writer.
pub(crate) struct View {
    inodes: ReadOnlyTable<u64, &'static [u8]>,
    dirents: ReadOnlyTable<(u64, &'static str), u64>,
}

impl Inodes for View {
    fn inode(&self, ino: Ino) -> FsResult<Inode> {
        let g = self.inodes.get(ino).map_err(db)?.ok_or(FsError::NotFound)?;
        decode(g.value())
    }
}

impl View {
    fn dir(&self, ino: Ino) -> FsResult<Inode> {
        let i = self.inode(ino)?;
        if i.kind == FileKind::Dir {
            Ok(i)
        } else {
            Err(FsError::NotDir)
        }
    }
    fn entry(&self, parent: Ino, name: &str) -> FsResult<Option<Ino>> {
        Ok(self
            .dirents
            .get((parent, name))
            .map_err(db)?
            .map(|g| g.value()))
    }
}

/// Where chunks this node lacks can be fetched from.
pub trait ChunkSource: Send + Sync {
    /// Ask peers for a chunk. `accept` says whether received bytes are the
    /// right chunk; a source tries another peer when it says no.
    fn fetch(&self, id: &ChunkId, accept: &dyn Fn(&[u8]) -> bool) -> Option<Vec<u8>>;

    /// Ask for several chunks at once, so their round trips overlap. The answers are in the order
    /// of `ids`, `None` for a chunk no peer supplied. `accept` says whether bytes are the chunk
    /// named by its first argument. The first chunk is the one a read waits for: a source tries
    /// harder for it than for the rest.
    fn fetch_many(
        &self,
        ids: &[ChunkId],
        accept: &dyn Fn(&ChunkId, &[u8]) -> bool,
    ) -> Vec<Option<Vec<u8>>> {
        ids.iter()
            .map(|id| self.fetch(id, &|d| accept(id, d)))
            .collect()
    }

    /// Whether, in the last fetch this thread made, a peer did not answer in time (as opposed
    /// to every peer asked saying it lacks the chunk).
    fn silent(&self) -> bool {
        false
    }
}

/// Most chunks a read fetches beyond the one it is waiting for, and the most bytes they add up to
/// (the daemon keeps 16 MiB of unclaimed replies, so this stays under it).
const READAHEAD_CHUNKS: usize = 8;
const READAHEAD_BYTES: u64 = 8 << 20;

/// Chunks fetched during one operation, and the one it is waiting for.
#[derive(Default)]
struct Spill {
    got: HashMap<ChunkId, Vec<u8>>,
    miss: Option<ChunkId>,
    /// The chunks after the missing one that a sequential read will want next.
    ahead: Vec<ChunkId>,
}

/// The chunks of `refs` worth fetching along with a missing one that precedes them.
fn readahead(refs: &[ChunkRef]) -> Vec<ChunkId> {
    let mut bytes = 0u64;
    refs.iter()
        .take(READAHEAD_CHUNKS)
        .take_while(|r| {
            bytes += u64::from(r.len);
            bytes <= READAHEAD_BYTES
        })
        .map(|r| r.id)
        .collect()
}

pub struct LocalFs {
    /// The metadata database; replaced once, when the node starts encrypting.
    db: RwLock<Arc<Database>>,
    /// The node's data directory: where the filesystem key is kept.
    dir: std::path::PathBuf,
    /// The key chunks and metadata are encrypted under, once the node belongs to an
    /// encrypted filesystem.
    key: Mutex<Option<crate::crypto::FsKey>>,
    /// Replica storage: chunks this node is responsible for.
    chunks: ChunkStore,
    /// Chunks written here that are not yet on all the nodes placement chose.
    staging: ChunkStore,
    /// Whether new chunks go to staging (the node belongs to a filesystem).
    replicating: AtomicBool,
    /// This member is storage-only: every filesystem operation is refused.
    storage_only: AtomicBool,
    staging_limit: AtomicU64,
    /// What the cluster can hold, as the daemon last worked it out.
    usable_bytes: AtomicU64,
    /// How long a replaced version is kept, in nanoseconds (the filesystem's window).
    keep_versions: AtomicU64,
    /// The instant of the oldest mark, 0 for none: versions that ended after it are kept
    /// whatever the window says.
    mark_floor: AtomicU64,
    /// Bytes only kept versions use, as the last GC pass found them (for `df`).
    version_bytes: AtomicU64,
    /// Bumped by every write commit, so a view derived from the tree knows when it is stale.
    tree_generation: AtomicU64,
    /// The chunks a file or kept version uses, as last looked up (see
    /// [`Self::refresh_used`]).
    used: Mutex<gc::Used>,
    /// The filesystem's copies and the directories with their own (see [`wants`]).
    policy: Mutex<wants::Policy>,
    /// The paths this member keeps in its cache (see [`keep`]).
    kept: Mutex<keep::Kept>,
    /// How many copies each chunk is wanted on, as the last [`Self::refresh_used`] found.
    wants: Mutex<wants::Wants>,
    /// Chunks fetched on demand; bounded, and apart from replica storage.
    cache: ChunkCache,
    /// Decoded chunks recently read, so small reads do not decode a chunk each.
    decoded: DecodedCache,
    source: Mutex<Option<Arc<dyn ChunkSource>>>,
    clock: Arc<dyn Clock>,
    config: NodeConfig,
    /// This node's member id; changes once, when it joins a filesystem.
    node: AtomicU32,
    /// Writes not yet committed, per file. Never held while a commit runs (it
    /// can wait on a peer): a commit marks its file busy and writers wait on `committed`.
    dirty: Mutex<HashMap<Ino, writebuf::Dirty>>,
    /// Signalled when a commit of a file's buffer ends.
    committed: Condvar,
    write_buffer_limit: AtomicU64,
    /// How long the tick leaves a written file alone; a nonzero delay lets a close wait for it.
    write_commit_delay: AtomicU64,
    /// The last commit failure logged by `flush_all_logged`.
    flush_error: Mutex<Option<String>>,
    /// Whether lazy commits have happened since the last durable one.
    unsynced: AtomicBool,
    /// Whether lazy commits other than applying peers' entries wait for a durable one.
    local_unsynced: AtomicBool,
    /// Since when peers' entries applied lazily wait for a durable commit; 0 when none wait.
    applied_unsynced_since: AtomicU64,
    /// What the log held at the last durable commit: all that peers are told of or sent.
    durable_frontier: Mutex<Frontier>,
    /// When the last lazy commit happened.
    last_lazy: AtomicU64,
    /// Woken when a write leaves work for the background tick.
    waker: OnceLock<Arc<Waker>>,
    /// Whether applying a peer's entries leaves the tree to [`Self::end_batch`].
    batching: AtomicBool,
    /// Whether a batch left the tree to rebuild.
    stale: AtomicBool,
    /// Objects read to bring the tree up to date with peers' entries.
    tree_reads: AtomicU64,
    /// Run inside every look at all metadata. For tests.
    survey_hook: Mutex<Option<SurveyHook>>,
    /// Run inside every durable commit. For tests.
    commit_hook: Mutex<Option<SurveyHook>>,
    /// The state transfers being taken in.
    transfers: Mutex<merge::Transfers>,
    /// Chunks a write commit has stored and not yet made a file refer to, and the removal
    /// protocol that respects them.
    pins: pins::Pins,
    /// Serialises operations on this node.
    lock: Mutex<()>,
    /// Latest hybrid logical clock value issued or seen by this node.
    hlc: Mutex<Hlc>,
}

fn check_name(name: &str) -> FsResult<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        Err(FsError::Invalid)
    } else if name.len() > NAME_MAX {
        Err(FsError::NameTooLong)
    } else {
        Ok(())
    }
}

fn is_acl(name: &str) -> bool {
    name.starts_with("system.posix_acl_")
}

/// Counter set while applied entries have not yet been reconciled into the tree.
const STALE: &str = "tree_stale";
/// Set once the tree was checked for files larger than their chunks (fixed in 1.13.7).
const SIZES_CHECKED: &str = "sizes_checked";
/// How many placed objects the last rebuild could not reach from the root.
const UNREACHED: &str = "tree_unreached";

/// The metadata database's page cache. redb's default is 1 GiB, which a daemon on a small
/// machine should not be allowed to fill as the filesystem grows; 64 MiB holds the metadata of
/// hundreds of thousands of files (a 43 MB file in the live cluster) and a miss is a page read.
const METADATA_CACHE_BYTES: usize = 64 << 20;

/// The metadata file in `dir`: encrypted under `key` when the node has one.
fn open_database(dir: &Path, key: Option<&crate::crypto::FsKey>) -> FsResult<Database> {
    match key {
        None => database_builder().create(dir.join(PLAIN_DB)).map_err(db),
        Some(key) => {
            // A plain file left by a start that was cut short while the node began
            // encrypting is superseded: the encrypted one was finished first.
            remove_if_present(&dir.join(PLAIN_DB))?;
            sealed_database(dir, key)
        }
    }
}

fn database_builder() -> redb::Builder {
    let mut builder = Database::builder();
    builder.set_cache_size(METADATA_CACHE_BYTES);
    builder
}

/// The encrypted metadata file in `dir`, created if absent.
fn sealed_database(dir: &Path, key: &crate::crypto::FsKey) -> FsResult<Database> {
    let file = crate::metacrypt::EncryptedFile::open(&dir.join(SEALED_DB), key.sector_cipher())
        .map_err(db)?;
    database_builder().create_with_backend(file).map_err(db)
}

fn remove_if_present(path: &Path) -> FsResult<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(db(e)),
        _ => Ok(()),
    }
}

/// The metadata file of a plain filesystem, and of an encrypted one.
pub const PLAIN_DB: &str = "meta.redb";
pub const SEALED_DB: &str = "meta.enc";

/// What [`LocalFs::on_each_survey`] runs.
type SurveyHook = Arc<dyn Fn() + Send + Sync>;

impl LocalFs {
    /// Run `hook` inside every look at all metadata from now on, with the locks that look
    /// holds: how a test makes one slow, or acts while one is under way.
    pub fn on_each_survey(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.survey_hook.lock().unwrap() = Some(Arc::new(hook));
    }

    /// Run `hook` inside every durable commit from now on: how a test counts them, or makes
    /// the disk slow.
    pub fn on_each_durable_commit(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.commit_hook.lock().unwrap() = Some(Arc::new(hook));
    }

    fn surveying(&self) {
        let hook = self.survey_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub fn open(
        dir: &Path,
        config: NodeConfig,
        cache_bytes: u64,
        clock: Arc<dyn Clock>,
    ) -> FsResult<Self> {
        std::fs::create_dir_all(dir).map_err(db)?;
        let key = crate::crypto::FsKey::load(dir).map_err(db)?;
        let database = open_database(dir, key.as_ref())?;
        let chunks = ChunkStore::open(&dir.join("chunks"))?;
        let staging = ChunkStore::open(&dir.join("staging"))?.recording_additions();
        let cache = ChunkCache::open(&dir.join("cache"), cache_bytes)?;
        let fs = Self {
            db: RwLock::new(Arc::new(database)),
            dir: dir.to_path_buf(),
            key: Mutex::new(key),
            chunks,
            staging,
            replicating: AtomicBool::new(false),
            storage_only: AtomicBool::new(false),
            staging_limit: AtomicU64::new(u64::MAX),
            usable_bytes: AtomicU64::new(0),
            version_bytes: AtomicU64::new(0),
            tree_generation: AtomicU64::new(0),
            used: Mutex::default(),
            policy: Mutex::default(),
            kept: Mutex::new(keep::Kept {
                paths: Self::read_kept(dir),
                generation: None,
            }),
            wants: Mutex::default(),
            keep_versions: AtomicU64::new(
                crate::config::DEFAULT_KEEP_VERSIONS_SECS * 1_000_000_000,
            ),
            mark_floor: AtomicU64::new(0),
            cache,
            decoded: DecodedCache::new(DEFAULT_DECODED_BYTES),
            source: Mutex::new(None),
            clock,
            node: AtomicU32::new(config.node.0),
            config,
            dirty: Mutex::new(HashMap::new()),
            committed: Condvar::new(),
            write_buffer_limit: AtomicU64::new(DEFAULT_WRITE_BUFFER),
            write_commit_delay: AtomicU64::new(0),
            flush_error: Mutex::new(None),
            unsynced: AtomicBool::new(false),
            local_unsynced: AtomicBool::new(false),
            applied_unsynced_since: AtomicU64::new(0),
            durable_frontier: Mutex::new(Frontier::new()),
            last_lazy: AtomicU64::new(0),
            waker: OnceLock::new(),
            batching: AtomicBool::new(false),
            stale: AtomicBool::new(false),
            tree_reads: AtomicU64::new(0),
            survey_hook: Mutex::new(None),
            commit_hook: Mutex::new(None),
            transfers: Mutex::default(),
            pins: pins::Pins::default(),
            lock: Mutex::new(()),
            hlc: Mutex::new(Hlc::ZERO),
        };
        fs.apply_key(fs.encryption_key().as_ref());
        fs.init()?;
        Ok(fs)
    }

    /// Set up what a new database needs and finish what a crashed run left half done.
    fn init(&self) -> FsResult<()> {
        self.run(true, |t| {
            let wall = t
                .counters
                .get("hlc_wall")
                .map_err(db)?
                .map_or(0, |g| g.value());
            let counter = t
                .counters
                .get("hlc_counter")
                .map_err(db)?
                .map_or(0, |g| g.value());
            *self.hlc.lock().unwrap() = Hlc {
                wall,
                counter: counter as u32,
                node: self.node(),
            };
            let fresh = t.inodes.get(ROOT_INO).map_err(db)?.is_none();
            if t.counters
                .get(history::VERSIONS_SINCE)
                .map_err(db)?
                .is_none()
            {
                t.counters
                    .insert(history::VERSIONS_SINCE, history::versions_since(fresh))
                    .map_err(db)?;
            }
            if fresh {
                let now = self.clock.now();
                let root = Inode {
                    kind: FileKind::Dir,
                    mode: 0o755,
                    nlink: 2,
                    size: 0,
                    mtime: now,
                    ctime: now,
                    parent: ROOT_INO,
                    content: Content::Inline(Vec::new()),
                    xattrs: BTreeMap::new(),
                };
                t.put(ROOT_INO, &root)?;
            }
            // Chunks of these were applied by an earlier run, which may have lost some.
            let mut suspect = std::collections::HashSet::new();
            for row in t.transfers.iter().map_err(db)? {
                suspect.insert(row.map_err(db)?.0.value().to_vec());
            }
            self.transfers.lock().unwrap().suspect = suspect;
            // A crash between a batch of applied entries and its reconcile.
            if t.counters.get(STALE).map_err(db)?.is_some() {
                self.reconcile(t)?;
            }
            // Before 1.13.7 a file written past inline content could show a size larger than
            // its chunks, the extra read as zeros; its versions in the log were right. Once,
            // look for such a file and rebuild the tree from the log if there is one.
            if t.counters.get(SIZES_CHECKED).map_err(db)?.is_none() {
                let mut wrong = 0u64;
                for row in t.inodes.iter().map_err(db)? {
                    let i: Inode = decode(row.map_err(db)?.1.value())?;
                    if let Content::Chunks(refs) = &i.content
                        && refs.iter().map(|r| u64::from(r.len)).sum::<u64>() != i.size
                    {
                        wrong += 1;
                    }
                }
                if wrong > 0 {
                    eprintln!(
                        "startfs: {wrong} files showed a size their content does not have; \
                         rebuilding the tree from the log"
                    );
                    self.reconcile(t)?;
                }
                t.counters.insert(SIZES_CHECKED, 1).map_err(db)?;
            }
            Ok(())
        })
    }

    pub fn node(&self) -> MemberId {
        MemberId(self.node.load(Ordering::SeqCst))
    }

    /// Chunks the decoded-chunk cache holds, their bytes and its limit.
    pub fn decoded_stats(&self) -> (u64, u64, u64) {
        self.decoded.stats()
    }

    /// Cap the memory used to keep recently read chunks decoded; 0 turns it off.
    pub fn set_read_cache_limit(&self, bytes: u64) {
        self.decoded.set_limit(bytes);
    }

    /// The filesystem key this node holds, if its filesystem is encrypted.
    pub fn encryption_key(&self) -> Option<crate::crypto::FsKey> {
        self.key.lock().unwrap().clone()
    }

    /// Seal what the chunk stores and the cache take from now on under `key`.
    fn apply_key(&self, key: Option<&crate::crypto::FsKey>) {
        for store in [&self.chunks, &self.staging] {
            store.set_key(key);
        }
        self.cache.set_key(key);
    }

    /// Start encrypting under `key`: keep it for the next start, then seal what is stored
    /// from now on. Chunks stored before keep reading as they were.
    pub fn set_encryption(&self, key: crate::crypto::FsKey) -> FsResult<()> {
        if let Some(held) = &*self.key.lock().unwrap() {
            // The same key again is fine; another filesystem's key is not.
            return if *held == key {
                Ok(())
            } else {
                Err(FsError::Invalid)
            };
        }
        // Metadata first. The node must be fresh: what the plain database holds is not
        // carried over. The encrypted file is finished before the key is kept, and a start
        // that finds the key takes the encrypted file, so a cut in between loses nothing.
        if !self.frontier()?.is_empty() {
            return Err(FsError::Invalid);
        }
        let guard = self.lock.lock().unwrap();
        remove_if_present(&self.dir.join(SEALED_DB))?;
        let sealed = sealed_database(&self.dir, &key)?;
        *self.db.write().unwrap() = Arc::new(sealed);
        drop(guard);
        self.init()?;
        key.save(&self.dir).map_err(db)?;
        remove_if_present(&self.dir.join(PLAIN_DB))?;
        self.apply_key(Some(&key));
        *self.key.lock().unwrap() = Some(key);
        Ok(())
    }

    /// Choose whether chunks this node stores from now on are compressed.
    pub fn set_compression(&self, mode: Compression) {
        self.chunks.set_compression(mode);
        self.staging.set_compression(mode);
        self.cache.set_compression(mode);
    }

    /// Run `f` on a snapshot of the tree, without the node lock.
    fn view<T>(&self, f: impl FnOnce(&View) -> FsResult<T>) -> FsResult<T> {
        let txn = self.db.read().unwrap().begin_read().map_err(db)?;
        let view = View {
            inodes: txn.open_table(INODES).map_err(db)?,
            dirents: txn.open_table(DIRENTS).map_err(db)?,
        };
        f(&view)
    }

    /// [`Self::fetching`] for read-only work on a [`View`].
    fn fetching_view<T>(&self, mut f: impl FnMut(&View, &mut Spill) -> FsResult<T>) -> FsResult<T> {
        let mut spill = Spill::default();
        loop {
            spill.miss = None;
            match self.view(|v| f(v, &mut spill)) {
                Err(FsError::Unavailable) if spill.miss.is_some() => {
                    let id = spill.miss.take().expect("checked");
                    let data = self.fetch_remote_ahead(&id, &spill.ahead)?;
                    spill.got.insert(id, data);
                }
                other => return other,
            }
        }
    }

    /// Declare this member storage-only (or not): it then refuses every filesystem operation,
    /// so nothing can read or write through it. `stats` stays open: it describes the chunk
    /// store the daemon reports on, not the files.
    pub fn set_storage_only(&self, on: bool) {
        self.storage_only.store(on, Ordering::SeqCst);
    }

    fn serving(&self) -> FsResult<()> {
        if self.storage_only.load(Ordering::SeqCst) {
            Err(FsError::StorageOnly)
        } else {
            Ok(())
        }
    }

    /// Take the member id assigned at join. Only valid before the node has
    /// written anything, since ids stamp log entries and inode numbers.
    pub fn set_node(&self, node: MemberId) {
        self.node.store(node.0, Ordering::SeqCst);
        self.hlc.lock().unwrap().node = node;
    }

    /// Run `f` in one transaction; read-only runs are rolled back.
    fn run<T>(&self, write: bool, f: impl FnOnce(&mut Tables<'_>) -> FsResult<T>) -> FsResult<T> {
        self.run_as(write, Durability::Immediate, f)
    }

    /// [`Self::run`] with a chosen durability. A `None` commit is atomic and
    /// visible at once but only reaches disk with the next durable commit
    /// (see [`Self::sync`]), which saves the fsyncs.
    fn run_as<T>(
        &self,
        write: bool,
        durability: Durability,
        f: impl FnOnce(&mut Tables<'_>) -> FsResult<T>,
    ) -> FsResult<T> {
        self.commit_as(write, durability, false, f)
    }

    /// [`Self::run_as`]; `applied` marks a lazy commit of peers' entries, which waits for
    /// [`Self::sync_applied_logged`] rather than the next sync of this node's own writes.
    fn commit_as<T>(
        &self,
        write: bool,
        durability: Durability,
        applied: bool,
        f: impl FnOnce(&mut Tables<'_>) -> FsResult<T>,
    ) -> FsResult<T> {
        self.commit_if(durability, applied, |t| f(t).map(|v| (v, write)))
    }

    /// [`Self::commit_as`] where `f` says whether it wrote anything to commit.
    fn commit_if<T>(
        &self,
        durability: Durability,
        applied: bool,
        f: impl FnOnce(&mut Tables<'_>) -> FsResult<(T, bool)>,
    ) -> FsResult<T> {
        let _guard = self.lock.lock().unwrap();
        let mut txn = self.db.read().unwrap().begin_write().map_err(db)?;
        txn.set_durability(durability).map_err(db)?;
        let out = {
            let mut t = Tables {
                inodes: txn.open_table(INODES).map_err(db)?,
                dirents: txn.open_table(DIRENTS).map_err(db)?,
                names: txn.open_table(NAMES).map_err(db)?,
                counters: txn.open_table(COUNTERS).map_err(db)?,
                log: txn.open_table(LOG).map_err(db)?,
                frontier: txn.open_table(FRONTIER).map_err(db)?,
                objects: txn.open_table(OBJECTS).map_err(db)?,
                conflicts: txn.open_table(CONFLICTS).map_err(db)?,
                orphans: txn.open_table(ORPHANS).map_err(db)?,
                logbase: txn.open_table(LOGBASE).map_err(db)?,
                history: txn.open_table(HISTORY).map_err(db)?,
                transfers: txn.open_table(TRANSFERS).map_err(db)?,
            };
            let out = f(&mut t);
            // What a durable commit makes safe to tell peers of.
            let durable = match (&out, durability) {
                (Ok((_, true)), Durability::Immediate) => Some(read_frontier(&t)?),
                _ => None,
            };
            out.map(|v| (v, durable))
        };
        match out {
            Ok(((v, true), durable)) => {
                if !matches!(durability, Durability::None) {
                    // Chunks first: nothing durable may refer to a chunk that is not.
                    self.chunks.sync()?;
                    self.staging.sync()?;
                    let hook = self.commit_hook.lock().unwrap().clone();
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                txn.commit().map_err(db)?;
                self.tree_generation.fetch_add(1, Ordering::SeqCst);
                let lazy = matches!(durability, Durability::None);
                if lazy {
                    let now = self.clock.now();
                    if applied {
                        let _first = self.applied_unsynced_since.compare_exchange(
                            0,
                            now.max(1),
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        );
                    } else {
                        self.last_lazy.store(now, Ordering::SeqCst);
                        self.local_unsynced.store(true, Ordering::SeqCst);
                    }
                } else {
                    self.local_unsynced.store(false, Ordering::SeqCst);
                    self.applied_unsynced_since.store(0, Ordering::SeqCst);
                }
                if let Some(f) = durable {
                    *self.durable_frontier.lock().unwrap() = f;
                }
                // A durable commit also persists the lazy ones before it.
                self.unsynced.store(lazy, Ordering::SeqCst);
                // Peers are waiting for the entry this commit logged.
                self.wake_tick();
                Ok(v)
            }
            other => {
                txn.abort().map_err(db)?;
                other.map(|((v, _), _)| v)
            }
        }
    }

    /// Make every lazy commit durable. Cheap when there is nothing to make durable.
    pub fn sync(&self) -> FsResult<()> {
        self.chunks.sync()?;
        self.staging.sync()?;
        if self.unsynced.load(Ordering::SeqCst) {
            // An empty durable commit persists the ones before it.
            self.run_as(true, Durability::Immediate, |_| Ok(()))?;
        }
        Ok(())
    }

    /// Wake `waker` when a write leaves work for the background tick.
    pub fn set_waker(&self, waker: Arc<Waker>) {
        // Set once, when the tick starts; a second call keeps the first.
        let _kept = self.waker.set(waker);
    }

    pub(super) fn wake_tick(&self) {
        if let Some(w) = self.waker.get() {
            w.wake();
        }
    }

    /// Whether the tick has writes of this node to commit or make durable, and
    /// so has to come back soon even if nobody wakes it.
    pub fn has_pending_writes(&self) -> bool {
        !self.dirty.lock().unwrap().is_empty() || self.has_unsynced()
    }

    /// Whether commits are waiting for a durable one.
    pub fn has_unsynced(&self) -> bool {
        self.unsynced.load(Ordering::SeqCst)
            || self.chunks.has_unsynced()
            || self.staging.has_unsynced()
    }

    /// [`Self::sync_local_logged`] once no lazy commit of this node's own has happened for
    /// `quiet` nanoseconds.
    pub fn sync_when_quiet(&self, quiet: Nanos) {
        let idle = self
            .clock
            .now()
            .saturating_sub(self.last_lazy.load(Ordering::SeqCst));
        if idle >= quiet {
            self.sync_local_logged();
        }
    }

    /// What the log held at the last durable commit. Peers are told of and sent no more, so a
    /// power cut cannot take back what they were told.
    pub fn durable_frontier(&self) -> Frontier {
        self.durable_frontier.lock().unwrap().clone()
    }

    /// [`Self::sync_logged`] for this node's own lazy commits and chunks only: peers' entries
    /// applied lazily wait for [`Self::sync_applied_logged`].
    pub fn sync_local_logged(&self) {
        let result = (|| {
            self.chunks.sync()?;
            self.staging.sync()?;
            if self.local_unsynced.load(Ordering::SeqCst) {
                self.run_as(true, Durability::Immediate, |_| Ok(()))?;
            }
            Ok(())
        })();
        self.log_failure(result, "could not sync");
    }

    /// Make peers' entries applied lazily durable when `quiet` (no more arrived) or once the
    /// oldest has waited `every` nanoseconds. Returns whether it synced.
    pub fn sync_applied_logged(&self, quiet: bool, every: Nanos) -> bool {
        let since = self.applied_unsynced_since.load(Ordering::SeqCst);
        if since == 0 || !(quiet || self.clock.now().saturating_sub(since) >= every) {
            return false;
        }
        self.sync_checked()
    }

    /// Whether peers' entries applied lazily wait for a durable commit.
    pub fn has_unsynced_applied(&self) -> bool {
        self.applied_unsynced_since.load(Ordering::SeqCst) != 0
    }

    /// [`Self::sync`] for callers with nobody to return the error to: logged
    /// once per distinct message, since the tick retries it.
    pub fn sync_logged(&self) {
        self.log_failure(self.sync(), "could not sync");
    }

    /// [`Self::sync_logged`], saying whether everything reached disk.
    pub fn sync_checked(&self) -> bool {
        let result = self.sync();
        let ok = result.is_ok();
        self.log_failure(result, "could not sync");
        ok
    }

    /// Log a failure once per distinct message; success re-arms the log.
    fn log_failure(&self, result: FsResult<()>, what: &str) {
        let mut last = self.flush_error.lock().unwrap();
        match result {
            Ok(()) => *last = None,
            Err(e) => {
                let msg = e.to_string();
                if last.as_deref() != Some(&msg) {
                    eprintln!("startfs: {what}: {msg}");
                    *last = Some(msg);
                }
            }
        }
    }

    fn attr(&self, ino: Ino, i: &Inode) -> Attr {
        Attr {
            ino,
            kind: i.kind,
            mode: i.mode,
            nlink: i.nlink,
            uid: self.config.uid,
            gid: self.config.gid,
            size: i.size,
            mtime: i.mtime,
            ctime: i.ctime,
        }
    }

    fn new_inode(
        &self,
        kind: FileKind,
        mode: u32,
        parent: Ino,
        content: Content,
        size: u64,
    ) -> Inode {
        let now = self.clock.now();
        Inode {
            kind,
            mode: mode & 0o7777,
            nlink: if kind == FileKind::Dir { 2 } else { 1 },
            size,
            mtime: now,
            ctime: now,
            parent,
            content,
            xattrs: BTreeMap::new(),
        }
    }

    /// Add a new entry under `parent`.
    fn add(&self, t: &mut Tables<'_>, parent: Ino, name: &str, inode: Inode) -> FsResult<Attr> {
        check_name(name)?;
        let mut p = t.dir(parent)?;
        if t.entry(parent, name)?.is_some() {
            return Err(FsError::Exists);
        }
        let ino = t.alloc_ino(self.node())?;
        t.put(ino, &inode)?;
        t.dirents.insert((parent, name), ino).map_err(db)?;
        p.mtime = self.clock.now();
        p.ctime = p.mtime;
        t.put(parent, &p)?;
        let snap = self.snapshot(&inode);
        let slot = self.emit(
            t,
            Op::Create {
                ino,
                kind: inode.kind,
                parent,
                name: name.to_string(),
                snap,
            },
        )?;
        t.set_slots(parent, name, &[(ino, slot)])?;
        Ok(self.attr(ino, &inode))
    }

    fn touch_dir(&self, t: &mut Tables<'_>, dir: Ino) -> FsResult<()> {
        let mut p = t.inode(dir)?;
        p.mtime = self.clock.now();
        p.ctime = p.mtime;
        t.put(dir, &p)
    }

    /// Where to fetch chunks this node does not hold.
    pub fn set_chunk_source(&self, source: Arc<dyn ChunkSource>) {
        *self.source.lock().unwrap() = Some(source);
    }

    /// A chunk held here, replica or cached, verified against its hash.
    /// This is what a peer's fetch is answered from.
    pub fn local_chunk(&self, id: &ChunkId) -> Option<Vec<u8>> {
        (self.chunks.get(id).ok())
            .or_else(|| self.staging.get(id).ok())
            .or_else(|| self.cache.get(id))
    }

    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// The bytes of a chunk, from memory when a recent read decoded them. A
    /// decoded chunk is used only while a copy is still held here (replica,
    /// staged or cached), so eviction and removal mean what they did before;
    /// using one counts as a use of the cached copy.
    fn chunk(&self, id: &ChunkId, spill: &mut Spill) -> FsResult<Arc<Vec<u8>>> {
        if let Some(data) = self.decoded.get(id)
            && (self.cache.touch(id) || self.has_replica(id) || self.has_staged(id))
        {
            return Ok(data);
        }
        if let Some(data) = self.local_chunk(id) {
            let data = Arc::new(data);
            self.decoded.put(*id, data.clone());
            return Ok(data);
        }
        if let Some(data) = spill.got.get(id) {
            return Ok(Arc::new(data.clone()));
        }
        spill.miss = Some(*id);
        Err(FsError::Unavailable)
    }

    /// Fetch a chunk from a peer, never accepting bytes that fail their hash.
    fn fetch_remote(&self, id: &ChunkId) -> FsResult<Vec<u8>> {
        let source = self.source.lock().unwrap().clone();
        let is_chunk = |d: &[u8]| blake3::hash(d).as_bytes() == id;
        let fetched = source.as_ref().and_then(|s| s.fetch(id, &is_chunk));
        match fetched {
            Some(data) if is_chunk(&data) => {
                self.cache.put_hashed(*id, &data);
                Ok(data)
            }
            // A local copy is damaged only if reading it says so: a copy that could not be
            // opened (out of descriptors, or replaced since the read missed it) is no reason
            // to report damage, and one that reads fine is the answer.
            _ => match self.chunks.get(id) {
                Ok(data) => Ok(data),
                // A damaged local copy that no peer could replace is an I/O error.
                Err(FsError::Io(why)) if why == crate::chunkstore::CORRUPT => Err(FsError::Io(why)),
                Err(_) if source.is_some_and(|s| s.silent()) => Err(FsError::TimedOut),
                Err(_) => Err(FsError::Unavailable),
            },
        }
    }

    /// [`Self::fetch_remote`] for a read that looks sequential: the chunks `ahead` that are not
    /// held here are requested in the same round trip and kept in the cache, so the reads that
    /// follow find them instead of each waiting for a peer.
    fn fetch_remote_ahead(&self, id: &ChunkId, ahead: &[ChunkId]) -> FsResult<Vec<u8>> {
        let mut ids = vec![*id];
        ids.extend(ahead.iter().filter(|a| !self.holds(a)).copied());
        if ids.len() == 1 {
            return self.fetch_remote(id);
        }
        let source = self.source.lock().unwrap().clone();
        let accept = |want: &ChunkId, d: &[u8]| blake3::hash(d).as_bytes() == want;
        let mut answers = source
            .map(|s| s.fetch_many(&ids, &accept))
            .unwrap_or_default();
        answers.resize(ids.len(), None);
        for (want, data) in ids.iter().zip(&answers).skip(1) {
            if let Some(data) = data
                && accept(want, data)
            {
                self.cache.put_hashed(*want, data);
            }
        }
        match answers.swap_remove(0) {
            Some(data) if accept(id, &data) => {
                self.cache.put_hashed(*id, &data);
                Ok(data)
            }
            _ => self.fetch_remote(id),
        }
    }

    /// Whether a chunk is held here, as a replica, staged or cached.
    fn holds(&self, id: &ChunkId) -> bool {
        self.has_replica(id) || self.has_staged(id) || self.cache.touch(id)
    }

    /// Run `f` with the given durability, fetching from peers (outside any lock) each chunk it
    /// finds missing and then running it again.
    fn fetching_as<T>(
        &self,
        write: bool,
        durability: Durability,
        mut f: impl FnMut(&mut Tables<'_>, &mut Spill) -> FsResult<T>,
    ) -> FsResult<T> {
        let mut spill = Spill::default();
        loop {
            spill.miss = None;
            match self.run_as(write, durability, |t| f(t, &mut spill)) {
                Err(FsError::Unavailable) if spill.miss.is_some() => {
                    let id = spill.miss.take().expect("checked");
                    let data = self.fetch_remote(&id)?;
                    spill.got.insert(id, data);
                }
                other => return other,
            }
        }
    }

    fn read_all(&self, i: &Inode, spill: &mut Spill) -> FsResult<Vec<u8>> {
        match &i.content {
            Content::Inline(b) => Ok(b.clone()),
            Content::Chunks(refs) => {
                let mut out = Vec::with_capacity(i.size as usize);
                for r in refs {
                    out.extend_from_slice(&self.chunk(&r.id, spill)?);
                }
                Ok(out)
            }
        }
    }

    /// Committed bytes of `[from, to)`; empty when the range is.
    fn read_committed(
        &self,
        i: &Inode,
        from: u64,
        to: u64,
        spill: &mut Spill,
    ) -> FsResult<Vec<u8>> {
        if from >= to {
            return Ok(Vec::new());
        }
        match &i.content {
            Content::Inline(b) => Ok(b[from as usize..to as usize].to_vec()),
            Content::Chunks(refs) => {
                let mut out = Vec::with_capacity((to - from) as usize);
                let mut pos = 0u64;
                for (n, r) in refs.iter().enumerate() {
                    let (start, stop) = (pos, pos + r.len as u64);
                    pos = stop;
                    if stop <= from {
                        continue;
                    }
                    if start >= to {
                        break;
                    }
                    let data = match self.chunk(&r.id, spill) {
                        Ok(data) => data,
                        Err(e) => {
                            // A read that starts at or before this chunk is moving through the
                            // file; one that lands inside it is more likely a random access.
                            if spill.miss.is_some() && from <= start {
                                spill.ahead = readahead(&refs[n + 1..]);
                            }
                            return Err(e);
                        }
                    };
                    let lo = from.saturating_sub(start) as usize;
                    let hi = (to.min(stop) - start) as usize;
                    out.extend_from_slice(&data[lo..hi]);
                }
                Ok(out)
            }
        }
    }

    /// Replace a file's content, chunking, deduplicating and compressing it.
    fn store<'a>(
        &'a self,
        i: &mut Inode,
        data: &[u8],
        pins: &mut Vec<pins::Pinned<'a>>,
    ) -> FsResult<()> {
        i.content = if data.len() <= INLINE_MAX {
            Content::Inline(data.to_vec())
        } else {
            let pieces: Vec<Piece<'_>> = chunker::split(data).into_iter().map(Piece::new).collect();
            self.make_room(&pieces)?;
            // Until the file refers to the chunks (the caller keeps `pins` past its commit), a
            // removal must not take one already on disk, which `keep_all` then does not rewrite.
            pins.push(self.pins.hold(pieces.iter().map(|p| p.id)));
            let ids = self.keep_all(&pieces)?;
            Content::Chunks(
                pieces
                    .iter()
                    .zip(ids)
                    .map(|(c, id)| ChunkRef {
                        id,
                        len: c.data.len() as u32,
                    })
                    .collect(),
            )
        };
        i.size = data.len() as u64;
        Ok(())
    }

    fn file(t: &impl Inodes, ino: Ino) -> FsResult<Inode> {
        let i = t.inode(ino)?;
        match i.kind {
            FileKind::File => Ok(i),
            FileKind::Dir => Err(FsError::IsDir),
            FileKind::Symlink => Err(FsError::Invalid),
        }
    }

    /// Conflict copies are named after a name: the one they lost, or their
    /// object's, and a removed directory shows only while something is in it.
    /// When such a name goes or moves here, or an object with copies
    /// is renamed, the tree is derived again, as every other node will from
    /// the log, so the copies are named alike everywhere.
    fn rename_copies(
        &self,
        t: &mut Tables<'_>,
        vacated: &[(Ino, &str)],
        moved: &[Ino],
    ) -> FsResult<()> {
        let mut stale = false;
        for (parent, name) in vacated {
            stale |= t.copies_at(*parent, name)? || t.is_ghost(*parent)?;
        }
        for ino in moved {
            stale |= t.has_copies(*ino)? || t.collides(*ino)?;
        }
        if stale { self.reconcile(t) } else { Ok(()) }
    }

    /// Remove one name and record it in the log. The object goes with its last name.
    fn remove_entry(&self, t: &mut Tables<'_>, parent: Ino, name: &str, ino: Ino) -> FsResult<()> {
        let slots = t.slots(parent, name, ino)?;
        t.dirents.remove((parent, name)).map_err(db)?;
        t.names.remove((parent, name)).map_err(db)?;
        let mut i = t.inode(ino)?;
        if i.kind != FileKind::Dir && i.nlink > 1 {
            i.nlink -= 1;
            i.ctime = self.clock.now();
            t.put(ino, &i)?;
            t.drop_conflict(ino, parent, name)?;
        } else {
            t.inodes.remove(ino).map_err(db)?;
            t.conflicts.remove(ino).map_err(db)?;
        }
        for (ino, slot) in slots {
            self.emit(t, Op::Unlink { ino, slot })?;
        }
        Ok(())
    }
}

impl FsOps for LocalFs {
    fn lookup(&self, parent: Ino, name: &str) -> FsResult<Attr> {
        self.serving()?;
        let attr = self.view(|t| {
            let p = t.dir(parent)?;
            let ino = match name {
                "." => parent,
                ".." => p.parent,
                _ => t.entry(parent, name)?.ok_or(FsError::NotFound)?,
            };
            Ok(self.attr(ino, &t.inode(ino)?))
        })?;
        Ok(self.with_buffered(attr))
    }

    fn getattr(&self, ino: Ino) -> FsResult<Attr> {
        self.serving()?;
        let attr = self.view(|t| Ok(self.attr(ino, &t.inode(ino)?)))?;
        Ok(self.with_buffered(attr))
    }

    fn setattr(&self, ino: Ino, set: SetAttr) -> FsResult<Attr> {
        self.serving()?;
        self.flush_ino(ino)?;
        // Lazy like create and unlink: a build truncates every file it rewrites (`>` opens with
        // O_TRUNC) and sets times on the rest, so an fsync per call dominates what it writes.
        // A resize to a size that needs new chunks stays durable: nothing durable may refer to a
        // chunk that is not (a truncate to zero stores inline, so it has none).
        let new_chunks = match set.size {
            Some(size) if size != 0 => {
                let i = self.view(|t| Self::file(t, ino))?;
                size != i.size
            }
            _ => false,
        };
        let durability = if new_chunks {
            Durability::Immediate
        } else {
            Durability::None
        };
        let mut pins = Vec::new();
        self.fetching_as(true, durability, |t, spill| {
            let mut i = t.inode(ino)?;
            let now = self.clock.now();
            if let Some(size) = set.size {
                let mut i2 = Self::file(t, ino)?;
                if size != i2.size {
                    let mut data = if size == 0 {
                        Vec::new() // nothing of the old content is kept
                    } else {
                        self.read_all(&i2, spill)?
                    };
                    data.resize(size as usize, 0);
                    self.store(&mut i2, &data, &mut pins)?;
                }
                i2.mtime = now;
                i = i2;
            }
            if let Some(mode) = set.mode {
                i.mode = mode & 0o7777;
            }
            if let Some(mtime) = set.mtime {
                i.mtime = mtime;
            }
            // uid/gid are accepted but ownership stays mapped to the local user.
            i.ctime = now;
            t.put(ino, &i)?;
            self.emit_set(t, ino, &i)?;
            Ok(self.attr(ino, &i))
        })
    }

    fn mkdir(&self, parent: Ino, name: &str, mode: u32) -> FsResult<Attr> {
        self.serving()?;
        self.run(true, |t| {
            let i = self.new_inode(FileKind::Dir, mode, parent, Content::Inline(Vec::new()), 0);
            self.add(t, parent, name, i)
        })
    }

    fn create(&self, parent: Ino, name: &str, mode: u32) -> FsResult<Attr> {
        self.serving()?;
        // Not durable until fsync or the next background sync: close is not a durability point.
        self.run_as(true, Durability::None, |t| {
            let i = self.new_inode(FileKind::File, mode, parent, Content::Inline(Vec::new()), 0);
            self.add(t, parent, name, i)
        })
    }

    fn symlink(&self, parent: Ino, name: &str, target: &str) -> FsResult<Attr> {
        self.serving()?;
        self.run(true, |t| {
            let content = Content::Inline(target.as_bytes().to_vec());
            let i = self.new_inode(
                FileKind::Symlink,
                0o777,
                parent,
                content,
                target.len() as u64,
            );
            self.add(t, parent, name, i)
        })
    }

    fn readlink(&self, ino: Ino) -> FsResult<String> {
        self.serving()?;
        self.view(|t| {
            let i = t.inode(ino)?;
            match (i.kind, i.content) {
                (FileKind::Symlink, Content::Inline(b)) => String::from_utf8(b)
                    .map_err(|_| FsError::Io("symlink target is not utf-8".into())),
                _ => Err(FsError::Invalid),
            }
        })
    }

    fn link(&self, ino: Ino, new_parent: Ino, new_name: &str) -> FsResult<Attr> {
        self.serving()?;
        // Lazy like create: a link drops no chunk references.
        let attr = self.run_as(true, Durability::None, |t| {
            check_name(new_name)?;
            let mut i = t.inode(ino)?;
            // Directories keep a single parent; a conflict copy is resolved by
            // moving or removing it, not by naming it twice.
            if i.kind == FileKind::Dir || t.conflicts.get(ino).map_err(db)?.is_some() {
                return Err(FsError::NotPermitted);
            }
            t.dir(new_parent)?;
            if t.entry(new_parent, new_name)?.is_some() {
                return Err(FsError::Exists);
            }
            i.nlink += 1;
            i.ctime = self.clock.now();
            t.put(ino, &i)?;
            t.dirents.insert((new_parent, new_name), ino).map_err(db)?;
            self.touch_dir(t, new_parent)?;
            let op = Op::Link {
                ino,
                parent: new_parent,
                name: new_name.to_string(),
            };
            let slot = self.emit(t, op)?;
            t.set_slots(new_parent, new_name, &[(ino, slot)])?;
            Ok(self.attr(ino, &i))
        })?;
        Ok(self.with_buffered(attr))
    }

    fn read(&self, ino: Ino, offset: u64, len: u32) -> FsResult<Vec<u8>> {
        self.serving()?;
        let to = offset.saturating_add(len as u64);
        // Taken first: a commit in between only makes the committed read newer.
        let buffered = self.buffered_part(ino, offset, to);
        self.fetching_view(|t, spill| {
            let i = Self::file(t, ino)?;
            let size = i.size.max(buffered.as_ref().map_or(0, |b| b.1));
            let end = to.min(size);
            if offset >= end {
                return Ok(Vec::new());
            }
            let mut out = self.read_committed(&i, offset, end.min(i.size), spill)?;
            out.resize((end - offset) as usize, 0);
            for (at, part) in buffered.iter().flat_map(|b| &b.0) {
                let at = (*at - offset) as usize;
                if at < out.len() {
                    let n = part.len().min(out.len() - at);
                    out[at..at + n].copy_from_slice(&part[..n]);
                }
            }
            Ok(out)
        })
    }

    fn write(&self, ino: Ino, offset: u64, data: &[u8]) -> FsResult<usize> {
        self.serving()?;
        self.buffered_write(ino, offset, data)
    }

    fn flush(&self, ino: Ino) -> FsResult<()> {
        self.serving()?;
        self.close_ino(ino)
    }

    fn fsync(&self, ino: Ino) -> FsResult<()> {
        self.serving()?;
        self.flush_ino(ino)?;
        self.sync()
    }

    fn unlink(&self, parent: Ino, name: &str) -> FsResult<()> {
        self.serving()?;
        // Lazy like create, so `rm -rf` pays no fsync per entry. The chunks it drops are removed
        // only after a durable commit (see `collect_garbage` and `drop_unreferenced`), so a
        // crash that brings the file back brings its chunks back too.
        self.run_as(true, Durability::None, |t| {
            t.dir(parent)?;
            let ino = t.entry(parent, name)?.ok_or(FsError::NotFound)?;
            let inode = t.inode(ino)?;
            if inode.kind == FileKind::Dir {
                return Err(FsError::IsDir);
            }
            self.remove_entry(t, parent, name, ino)?;
            self.touch_dir(t, parent)?;
            self.rename_copies(t, &[(parent, name)], &[ino])
        })
    }

    fn rmdir(&self, parent: Ino, name: &str) -> FsResult<()> {
        self.serving()?;
        self.run_as(true, Durability::None, |t| {
            t.dir(parent)?;
            let ino = t.entry(parent, name)?.ok_or(FsError::NotFound)?;
            t.dir(ino)?;
            if !t.is_empty_dir(ino)? {
                return Err(FsError::NotEmpty);
            }
            self.remove_entry(t, parent, name, ino)?;
            self.touch_dir(t, parent)?;
            self.rename_copies(t, &[(parent, name)], &[ino])
        })
    }

    fn rename(&self, parent: Ino, name: &str, new_parent: Ino, new_name: &str) -> FsResult<()> {
        self.serving()?;
        self.run(true, |t| {
            check_name(new_name)?;
            t.dir(parent)?;
            t.dir(new_parent)?;
            let src = t.entry(parent, name)?.ok_or(FsError::NotFound)?;
            let mut src_inode = t.inode(src)?;
            let is_dir = src_inode.kind == FileKind::Dir;
            if is_dir {
                // A directory cannot move beneath itself.
                let mut cur = new_parent;
                loop {
                    if cur == src {
                        return Err(FsError::Invalid);
                    }
                    if cur == ROOT_INO {
                        break;
                    }
                    cur = t.inode(cur)?.parent;
                }
            }
            let mut changed = vec![src];
            if let Some(dst) = t.entry(new_parent, new_name)? {
                if dst == src {
                    return Ok(());
                }
                changed.push(dst);
                let dst_is_dir = t.inode(dst)?.kind == FileKind::Dir;
                match (is_dir, dst_is_dir) {
                    (true, false) => return Err(FsError::NotDir),
                    (false, true) => return Err(FsError::IsDir),
                    (true, true) if !t.is_empty_dir(dst)? => return Err(FsError::NotEmpty),
                    _ => {}
                }
                self.remove_entry(t, new_parent, new_name, dst)?;
            }
            let slots = t.slots(parent, name, src)?;
            t.dirents.remove((parent, name)).map_err(db)?;
            t.names.remove((parent, name)).map_err(db)?;
            t.dirents.insert((new_parent, new_name), src).map_err(db)?;
            t.set_slots(new_parent, new_name, &slots)?;
            src_inode.parent = new_parent;
            src_inode.ctime = self.clock.now();
            t.put(src, &src_inode)?;
            for (ino, slot) in slots {
                let op = Op::Rename {
                    ino,
                    slot,
                    parent: new_parent,
                    name: new_name.to_string(),
                };
                self.emit(t, op)?;
            }
            self.touch_dir(t, parent)?;
            self.touch_dir(t, new_parent)?;
            if parent == merge::lost_found_ino() {
                // Leaving `lost+found` may empty it, and it then goes away.
                self.reconcile(t)
            } else {
                self.rename_copies(t, &[(parent, name), (new_parent, new_name)], &changed)
            }
        })
    }

    fn readdir(&self, ino: Ino) -> FsResult<Vec<DirEntry>> {
        self.serving()?;
        self.view(|t| {
            t.dir(ino)?;
            let mut out = Vec::new();
            for row in t.dirents.range((ino, "")..(ino + 1, "")).map_err(db)? {
                let (k, v) = row.map_err(db)?;
                let child = v.value();
                out.push(DirEntry {
                    name: k.value().1.to_string(),
                    ino: child,
                    kind: t.inode(child)?.kind,
                });
            }
            Ok(out)
        })
    }

    fn setxattr(&self, ino: Ino, name: &str, value: &[u8]) -> FsResult<()> {
        self.serving()?;
        if is_acl(name) {
            return Err(FsError::NotSupported);
        }
        if name.is_empty() {
            return Err(FsError::Invalid);
        }
        self.run(true, |t| {
            let mut i = t.inode(ino)?;
            i.xattrs.insert(name.to_string(), value.to_vec());
            i.ctime = self.clock.now();
            t.put(ino, &i)?;
            self.emit_set(t, ino, &i)
        })
    }

    fn getxattr(&self, ino: Ino, name: &str) -> FsResult<Vec<u8>> {
        self.serving()?;
        if is_acl(name) {
            return Err(FsError::NotSupported);
        }
        self.view(|t| {
            t.inode(ino)?
                .xattrs
                .get(name)
                .cloned()
                .ok_or(FsError::NoData)
        })
    }

    fn listxattr(&self, ino: Ino) -> FsResult<Vec<String>> {
        self.serving()?;
        self.view(|t| Ok(t.inode(ino)?.xattrs.into_keys().collect()))
    }

    fn removexattr(&self, ino: Ino, name: &str) -> FsResult<()> {
        self.serving()?;
        if is_acl(name) {
            return Err(FsError::NotSupported);
        }
        self.run(true, |t| {
            let mut i = t.inode(ino)?;
            i.xattrs.remove(name).ok_or(FsError::NoData)?;
            i.ctime = self.clock.now();
            t.put(ino, &i)?;
            self.emit_set(t, ino, &i)
        })
    }

    fn stats(&self) -> FsResult<StoreStats> {
        // Space used counts what has been written so far, buffered or not.
        self.flush_all_logged(false, 0);
        self.chunks.stats()
    }

    fn space(&self) -> FsResult<Space> {
        self.serving()?;
        let used_bytes = self.used_bytes()?;
        Ok(Space {
            used_bytes,
            total_bytes: self.usable_bytes.load(Ordering::SeqCst).max(used_bytes),
        })
    }
}

impl Drop for LocalFs {
    /// A clean shutdown commits what is still buffered.
    fn drop(&mut self) {
        self.flush_all_logged(true, 0);
        self.sync_logged();
    }
}
