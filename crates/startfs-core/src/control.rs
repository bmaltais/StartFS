//! The control interface: how the CLI (and the test harness) talks to the
//! daemon over a local unix socket. One JSON request line, one JSON response line.

use crate::activity::ActivityReport;
use crate::cache::CacheStats;
use crate::daemon::Daemon;
use crate::error::Error;
use crate::fs::ConflictCopy;
use crate::load::Load;
use crate::members::MemberId;
use crate::ops::Nanos;
use crate::upgrade::Progress;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    Create {
        name: String,
        copies: u32,
        /// Encrypt chunks and metadata at rest; a plain filesystem unless asked.
        #[serde(default)]
        encrypt: bool,
    },
    /// Make a new recovery key for an encrypted filesystem. A last resort: the original is
    /// never kept, so a person who lost it asks a running member for another.
    RecoveryKey,
    Status,
    /// This node's recent traffic, tick timings, queues and resource use.
    Activity,
    /// Ask every reachable member for its storage figures.
    NodeStats,
    /// Reclaim the chunks no file uses on every member now, instead of after
    /// the retention period. The reclaim gate still applies.
    Purge,
    /// Mint another join token (valid for the configured time).
    NewToken,
    /// Mint a join token that stops working after `ttl_secs` (for `startfs add`, which revokes it too).
    NewTokenFor {
        ttl_secs: u64,
    },
    /// Change settings of this node; unset fields stay as they are.
    Config {
        offer_bytes: Option<u64>,
        /// Change the share of new copies this node takes (0: follow the offer).
        #[serde(default)]
        weight_bytes: Option<u64>,
        /// Change the filesystem's number of copies (for every member).
        #[serde(default)]
        copies: Option<u32>,
        /// Switch the activity counters on or off, until the daemon restarts.
        #[serde(default)]
        activity: Option<bool>,
        /// Declare where this node lives; empty clears it (it is then its own site).
        #[serde(default)]
        site: Option<String>,
        /// Make this node a storage-only member, or an ordinary one again.
        #[serde(default)]
        storage_only: Option<bool>,
        /// Change how long the filesystem keeps versions, in seconds (for every member).
        #[serde(default)]
        keep_versions_secs: Option<u64>,
    },
    /// Give the directory at `path` (a mount path or a filesystem path) its own number of
    /// copies, or with `None` take its entry away so it follows the filesystem's again.
    SetDirCopies {
        path: String,
        copies: Option<u32>,
    },
    /// Keep the file or directory at `path` in this node's cache (`keep`), or let it go.
    KeepLocal {
        path: String,
        keep: bool,
    },
    /// Drop what this node's cache holds that is not kept.
    FreeSpace,
    /// Make a token we issued stop working.
    Revoke {
        token: String,
    },
    /// Hand this node's data to the others, then leave the filesystem.
    Leave,
    /// Remove a member that is gone for good; its data is re-replicated.
    Remove {
        member: MemberId,
    },
    /// Move the cluster to a release (the latest stable one when none is named); with
    /// `force`, every member restarts on it even though its mount is in use.
    Update {
        release: Option<String>,
        #[serde(default)]
        force: bool,
    },
    /// The versions of the file at a path (in the filesystem, or under the mount).
    History {
        path: String,
    },
    /// Bring the file at a path back to the version it held at `at` (a restore point),
    /// or for a directory every file under it.
    Restore {
        path: String,
        at: Nanos,
    },
    /// Like `Restore`, at the instant of the named mark.
    RestoreMark {
        path: String,
        mark: String,
    },
    /// Name the current instant (a mark), so the versions needed to restore to it are
    /// kept past the window.
    MarkCreate {
        name: String,
    },
    /// Remove a mark; what only it kept is released.
    MarkDelete {
        name: String,
    },
    /// The marks of the filesystem, oldest first.
    Marks,
    /// Join the filesystem named by a token, optionally setting our space offer.
    Join {
        token: String,
        offer_bytes: Option<u64>,
        /// The site to declare on joining; empty for none.
        #[serde(default)]
        site: String,
        /// Join as a storage-only member: hold a replica, never serve the filesystem.
        #[serde(default)]
        storage_only: bool,
        /// The recovery key of an encrypted filesystem, to join it or to come back to it.
        #[serde(default)]
        recovery_key: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesystemInfo {
    pub id: String,
    pub name: String,
    /// N: copies of every chunk. Set at creation; `config --copies` changes it.
    pub copies: u32,
    /// Bumped each time `copies` is changed; the highest wins when members disagree.
    #[serde(default)]
    pub copies_rev: u64,
    /// How long a member may be unseen before repair treats it as lost.
    #[serde(default = "default_grace")]
    pub repair_grace_secs: u64,
    /// How long a chunk nothing references is kept before GC removes it.
    #[serde(default = "default_retention")]
    pub gc_retention_secs: u64,
    /// Days the extra copies made for a sleeping member are kept once it is
    /// back; 0 means no stand-in copies are made for members that are only asleep.
    #[serde(default = "default_standin_days")]
    pub standin_days: u64,
    /// How long an overwritten or deleted file keeps its earlier version, from
    /// when it was replaced; 0 keeps none. `config --keep-versions` changes it.
    #[serde(default = "default_keep_versions")]
    pub keep_versions_secs: u64,
    /// Bumped each time `keep_versions_secs` is changed; the highest wins.
    #[serde(default)]
    pub keep_versions_rev: u64,
    /// Chunks and metadata are encrypted at rest; joining takes a recovery key.
    #[serde(default)]
    pub encrypted: bool,
    /// Directories that hold a number of copies of their own instead of `copies`, by path
    /// (`/scratch` is 1, `/photos` is 3). The nearest directory above a file with an entry
    /// decides; a chunk several files use gets the highest of theirs.
    #[serde(default)]
    pub dir_copies: std::collections::BTreeMap<String, u32>,
    /// Bumped each time `dir_copies` is changed; the highest wins when members disagree.
    #[serde(default)]
    pub dir_copies_rev: u64,
    /// The marks by name, with the ones deleted kept as tombstones so a member that was away
    /// does not bring a deleted one back (ADR 0012).
    #[serde(default)]
    pub marks: std::collections::BTreeMap<String, MarkEntry>,
}

/// One name in the marks table. A live mark has an odd `rev`, a deleted one an even `rev`
/// (creating takes it from 0 to 1, deleting adds 1, creating again adds 1 more), so two
/// members never disagree about whether a mark is deleted at the same revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkEntry {
    /// The instant the mark names, on the creating member's clock.
    pub at: Nanos,
    /// The member that created it.
    pub by: MemberId,
    pub rev: u64,
}

impl MarkEntry {
    pub fn deleted(&self) -> bool {
        self.rev.is_multiple_of(2)
    }
}

/// A live mark as `mark list` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkInfo {
    pub name: String,
    pub at: Nanos,
    pub by: MemberId,
}

impl FilesystemInfo {
    /// The marks that exist (deleted names left out), oldest first.
    pub fn live_marks(&self) -> Vec<MarkInfo> {
        let mut out: Vec<MarkInfo> = self
            .marks
            .iter()
            .filter(|(_, e)| !e.deleted())
            .map(|(name, e)| MarkInfo {
                name: name.clone(),
                at: e.at,
                by: e.by,
            })
            .collect();
        out.sort_by(|a, b| (a.at, &a.name).cmp(&(b.at, &b.name)));
        out
    }

    /// The most copies any chunk may be wanted on: `copies`, or a directory's higher own.
    pub fn most_copies(&self) -> u32 {
        self.dir_copies
            .values()
            .copied()
            .fold(self.copies, u32::max)
    }
}

fn default_keep_versions() -> u64 {
    crate::config::DEFAULT_KEEP_VERSIONS_SECS
}

fn default_standin_days() -> u64 {
    crate::config::DEFAULT_STANDIN_DAYS
}

fn default_grace() -> u64 {
    30 * 60
}

fn default_retention() -> u64 {
    7 * 24 * 3600
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeState {
    Online,
    /// Not heard from recently.
    Down,
    /// Unseen past the repair grace period: its copies no longer count.
    Lost,
    /// Handing its data to the others before it goes.
    Leaving,
    /// Restarting on a new release: the others expect it back within its upgrade pause.
    Upgrading,
    /// This daemon has just started and not yet heard from the member: neither up nor down.
    Unknown,
}

/// One member of the filesystem, as `status` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberStatus {
    pub id: MemberId,
    pub addr: String,
    pub state: NodeState,
    /// Space the member offers to the filesystem.
    pub offer_bytes: u64,
    /// The share of new copies it takes when that differs from the offer; 0
    /// means the offer.
    #[serde(default)]
    pub weight_bytes: u64,
    /// The site the member declared; empty when it has none.
    #[serde(default)]
    pub site: String,
    /// Whether the member is storage-only: it holds replicas and never serves the filesystem.
    #[serde(default)]
    pub storage_only: bool,
    /// Whether this is the node answering.
    pub is_self: bool,
    /// Why this node cannot reach the member, when it is not up (for example a protocol
    /// version mismatch).
    #[serde(default)]
    pub problem: Option<String>,
    /// Seconds the extra copies made for this member are still kept, when it
    /// was seen asleep lately (its chunks stay at N reachable copies meanwhile).
    #[serde(default)]
    pub standin_secs_left: Option<u64>,
    /// When the cluster last saw the member, when it is not up.
    #[serde(default)]
    pub last_seen: Option<LastSeen>,
    /// Round-trip time from this node to the member, in microseconds, when
    /// it is up and a measurement exists. Never set for this node itself.
    #[serde(default)]
    pub rtt_micros: Option<u64>,
    /// How far behind the member is, when it is up but its tick or inbox is
    /// backed up. Up members that are behind get no new copies until they catch up.
    #[serde(default)]
    pub behind: Option<Load>,
    /// The release the member runs, as it gossips it (this node's own for itself).
    #[serde(default)]
    pub release: Option<String>,
    /// The protocol version it speaks, when known: members that are not up on this
    /// node's protocol show the one they were seen to speak.
    #[serde(default)]
    pub protocol: Option<u8>,
    /// How far the member has got with the upgrade under way, when it has work to do.
    #[serde(default)]
    pub upgrade: Option<Progress>,
}

/// The upgrade the cluster is carrying out, or the release it last moved to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeStatus {
    /// The release the cluster is moving to.
    pub release: String,
    /// Whether it changes the protocol, so that every member swaps on one go-signal:
    /// known once this node has staged it.
    pub lockstep: Option<bool>,
    /// The go-signal of a lockstep upgrade was sent.
    pub go: bool,
    /// Every member that is up runs the release.
    pub complete: bool,
    /// Members seen speaking another protocol than this node: the cluster is split.
    pub split: Vec<MemberId>,
}

/// How long ago any member last heard from a member that is not up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastSeen {
    pub secs_ago: u64,
    /// False when no member remembers a sighting, so the figure is only how
    /// long this daemon has been running: the real gap is at least that.
    pub exact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub chunks: u64,
    pub stored_bytes: u64,
    /// Space this node offers to the filesystem.
    pub offer_bytes: u64,
}

/// Where the space went: what the files add up to, what dedup and
/// compression make of it, and this node's share of the replicas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Efficiency {
    /// Bytes the files in the tree add up to (what the user stored).
    pub logical_bytes: u64,
    /// Plaintext bytes of the distinct chunks the tree references (inline files not included).
    pub referenced_bytes: u64,
    /// Bytes of small files kept in the metadata rather than in chunks.
    #[serde(default)]
    pub inline_bytes: u64,
    /// Plaintext bytes of the referenced chunks this node holds.
    pub local_plain_bytes: u64,
    /// What those chunks take on this node's disk.
    pub local_disk_bytes: u64,
    /// Of those, stored as is because compression did not help.
    pub raw_chunks: u64,
    /// Compressed with zstd.
    pub zstd_chunks: u64,
    /// Plaintext bytes of the chunks compressed with zstd.
    #[serde(default)]
    pub zstd_plain_bytes: u64,
    /// Plaintext bytes of the distinct chunks that only kept versions use: what
    /// history holds beyond the tree. `df` counts it as used.
    #[serde(default)]
    pub version_bytes: u64,
    /// Of `version_bytes`, those that only a mark keeps: the window alone would have released them.
    #[serde(default)]
    pub mark_bytes: u64,
}

/// One node's storage figures: what it holds and how well it is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStats {
    pub usage: Usage,
    pub efficiency: Efficiency,
    /// Bytes on the node's disk that no file uses, waiting for garbage collection.
    pub pending_gc_bytes: u64,
}

/// A member's answer to a node-stats query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeReport {
    pub member: MemberId,
    pub addr: String,
    /// Whether this is the node that was asked.
    pub is_self: bool,
    /// `None` when the member did not answer: it is down or unreachable.
    pub stats: Option<NodeStats>,
}

/// Chunks written here that are waiting for replication to finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Staging {
    pub chunks: u64,
    pub bytes: u64,
    /// The member most of these chunks wait on, and how many chunks that is.
    pub waiting_on: Option<(MemberId, u64)>,
}

/// How safe a chunk (or the worst chunk of a file) is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier {
    /// All N copies exist on distinct nodes.
    Healthy,
    /// Fewer than N copies.
    Degraded,
    /// A single copy.
    AtRisk,
}

/// Chunks held on `copies` distinct nodes, fewer than N.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shortfall {
    pub copies: u32,
    pub chunks: u32,
}

/// Chunks a member that is not up last reported as a single copy (zero when it
/// reported none). Others may have been given a copy since, but nobody else
/// knows of these chunks, so they may exist only on that member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stranded {
    pub member: MemberId,
    pub chunks: u32,
    /// How old the report is.
    pub secs_ago: u64,
}

impl Shortfall {
    pub fn tier(&self) -> Tier {
        crate::replication::tier(self.copies)
    }
}

/// Chunks being re-replicated after a member was lost, still to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repair {
    /// Chunks down to a single copy: repaired first.
    pub at_risk: u32,
    /// Chunks with more than one but fewer than N copies.
    pub degraded: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrubState {
    /// Nothing to do until the next pass is due.
    Idle,
    /// A pass is under way.
    Running,
    /// A pass is due or under way, but the machine is on battery power.
    PausedOnBattery,
}

/// The background scrub that re-reads every replica to catch silent corruption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrubStatus {
    pub state: ScrubState,
    /// When the last full pass finished.
    pub last_pass: Option<Nanos>,
    /// When the next full pass starts.
    pub next_pass: Option<Nanos>,
    /// Replicas the pass under way has yet to check.
    pub remaining: u64,
    /// Replicas found corrupt and still being re-fetched from other copies.
    pub healing: u32,
}

/// How much metadata history this node keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogStatus {
    /// Operation log entries not yet compacted away.
    pub entries: u64,
    /// Objects (files, directories, symlinks) whose merge state is kept,
    /// deleted ones included until every member has seen the delete.
    pub objects: u64,
}

/// One version of the file at a path, as `history` lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionInfo {
    /// When it was written: the restore point that names it.
    pub written: Nanos,
    /// When it was overwritten or deleted; `None` for what the path holds now.
    pub replaced: Option<Nanos>,
    /// Whether it ended with the file's deletion.
    pub deleted: bool,
    pub size: u64,
}

/// What a restore wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RestoreReport {
    /// Files and symlinks brought back to the version they held at the restore point.
    pub restored: u64,
    /// Those left as they are because something of another kind (a directory) is there now.
    pub blocked: u64,
}

/// Who a purge was sent to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeReport {
    /// Members told to purge now, this one included: those that are up.
    pub asked: Vec<MemberId>,
    /// Members that are away: each is told once it is back and has caught up.
    #[serde(default)]
    pub deferred: Vec<MemberId>,
}

/// What `update` set in motion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateReport {
    /// The release the cluster is moving to, resolved to a concrete tag.
    pub release: String,
    /// Every member that is up already runs it, so nothing was started.
    pub already_on_it: bool,
}

/// Garbage collection of chunks no file references any more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcStatus {
    /// Orphans on this node not yet reclaimed (retention or the reclaim gate).
    pub pending_chunks: u64,
    pub pending_bytes: u64,
    /// Reclaimed by this daemon since it started.
    pub reclaimed_chunks: u64,
    pub reclaimed_bytes: u64,
    /// Members the reclaim gate is waiting to catch up with before it lets
    /// eligible orphans go. Empty when it holds nothing back.
    pub waiting_on: Vec<MemberId>,
    /// A purge is under way on this node: orphans are reclaimed as soon as
    /// the gate allows, whatever the retention period.
    #[serde(default)]
    pub purging: bool,
}

/// The overall answer to "is my data safe right now?", worst condition first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    /// Every file has all the copies that can exist and every member is reachable.
    Safe,
    /// Redundancy is reduced: a member is unreachable or copies are still being made.
    Degraded,
    /// Some data exists as a single copy.
    AtRisk,
    /// Fewer storage nodes than N: everything possible is done, but N copies cannot exist.
    BestEffort,
}

impl Verdict {
    pub fn describe(self) -> &'static str {
        match self {
            Verdict::Safe => "safe",
            Verdict::Degraded => "degraded",
            Verdict::AtRisk => "at risk",
            Verdict::BestEffort => "best-effort",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// The daemon was told to stop and is winding down.
    #[serde(default)]
    pub stopping: bool,
    /// `None` until a filesystem is created or joined.
    pub verdict: Option<Verdict>,
    /// `None` until a filesystem is created or joined.
    pub filesystem: Option<FilesystemInfo>,
    pub node_state: NodeState,
    /// Replica storage on this node.
    pub usage: Usage,
    /// Dedup, compression and this node's share of the replicas.
    #[serde(default)]
    pub efficiency: Efficiency,
    /// Local staging area: written here, not yet released after replication.
    pub staging: Staging,
    /// Chunks fetched from peers; separate from replica storage.
    pub cache: CacheStats,
    /// The paths this node keeps in its cache.
    #[serde(default)]
    pub kept_local: Vec<String>,
    /// Members of the filesystem, by id.
    pub members: Vec<MemberStatus>,
    /// The upgrade under way, or the release the cluster last moved to.
    #[serde(default)]
    pub upgrade: Option<UpgradeStatus>,
    pub nodes: u32,
    /// Best-effort redundancy: min(N, nodes) copies are actually possible.
    pub copies_possible: u32,
    /// Roughly how much data fits: offered space divided by N.
    pub usable_bytes: u64,
    /// Chunks not yet on N nodes anywhere in the cluster, as far as the
    /// reachable members report, counted by how many copies they have, fewest first.
    pub unreplicated: Vec<Shortfall>,
    /// Re-replication under way, summed over this node and the reachable members.
    pub repair: Option<Repair>,
    /// Chunks this node holds that it is still asking the other members about, after a restart
    /// or a change of membership: not counted as short of copies until the answers are in.
    #[serde(default)]
    pub rechecking: u64,
    /// Members whose replication state is missing from `unreplicated` and
    /// `repair`: unreachable, or not heard from yet. Empty when the view is complete.
    pub unheard: Vec<MemberId>,
    /// Single-copy chunks that members not up last reported, which may now
    /// exist only on them.
    #[serde(default)]
    pub stranded: Vec<Stranded>,
    pub scrub: ScrubStatus,
    pub log: LogStatus,
    pub gc: GcStatus,
    /// Things the user should know: redundancy that cannot be met, full nodes.
    pub warnings: Vec<String>,
    /// Conflict copies awaiting the user's attention (delete one to resolve it).
    pub conflicts: Vec<ConflictCopy>,
    /// Set when the tick thread was busy more than 80% of the last minute;
    /// `startfs activity` has the detail.
    #[serde(default)]
    pub tick_busy: Option<TickBusy>,
}

/// The tick thread is the bottleneck, as far as the last minute shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickBusy {
    pub percent: u32,
    pub avg_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    Created {
        token: String,
        /// The recovery key, shown this once, when the filesystem is encrypted.
        #[serde(default)]
        recovery_key: Option<String>,
    },
    /// A new recovery key.
    RecoveryKey {
        key: String,
    },
    Joined,
    Done,
    Status(Box<Status>),
    Activity(Box<ActivityReport>),
    Purged(PurgeReport),
    Updating(UpdateReport),
    NodeStats(Vec<NodeReport>),
    History(Vec<VersionInfo>),
    Restored(RestoreReport),
    Mark(MarkInfo),
    Marks(Vec<MarkInfo>),
    Kept(crate::fs::KeepReport),
    Freed {
        bytes: u64,
    },
    Error(String),
}

/// A running control server; the socket is removed when this is dropped.
pub struct Server {
    path: PathBuf,
    /// A handle on the listening socket, to wake the thread blocked in accept on it.
    listener: UnixListener,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    requests: Arc<Requests>,
}

/// The longest [`Server::drop`] waits for requests under way: a stop must not hang on one
/// that fetches from members that do not answer.
const REQUESTS_END_WITHIN: Duration = Duration::from_secs(10);

/// The connections whose request threads still hold the daemon.
#[derive(Default)]
struct Requests {
    open: Mutex<HashMap<u64, UnixStream>>,
    ended: Condvar,
}

/// Takes its connection out of [`Requests`] when dropped.
struct OpenRequest {
    requests: Arc<Requests>,
    id: u64,
}

impl Drop for OpenRequest {
    fn drop(&mut self) {
        self.requests.open.lock().unwrap().remove(&self.id);
        self.requests.ended.notify_all();
    }
}

pub fn serve(daemon: Arc<Daemon>, path: &Path) -> std::io::Result<Server> {
    #[allow(
        clippy::let_underscore_must_use,
        reason = "a stale socket file may not exist"
    )]
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let wake_handle = listener.try_clone()?;
    let requests = Arc::new(Requests::default());
    let tracked = requests.clone();
    let thread = std::thread::spawn(move || {
        let mut next = 0;
        while !flag.load(Ordering::SeqCst) {
            // Blocks until a client connects; `Server::drop` connects once to end the wait.
            match listener.accept() {
                Ok((stream, _)) => {
                    if flag.load(Ordering::SeqCst) {
                        break;
                    }
                    // A client that cannot be tracked is hung up on.
                    let Ok(handle) = stream.try_clone() else {
                        continue;
                    };
                    next += 1;
                    tracked.open.lock().unwrap().insert(next, handle);
                    let request = OpenRequest {
                        requests: tracked.clone(),
                        id: next,
                    };
                    let d = daemon.clone();
                    std::thread::spawn(move || {
                        #[allow(
                            clippy::let_underscore_must_use,
                            reason = "a client that hung up cannot be told"
                        )]
                        let _ = answer(&d, stream);
                        // Only then is the request over: `Server::drop` waits for this.
                        drop(d);
                        drop(request);
                    });
                }
                // A failed accept (a client that left before it was taken, no descriptors
                // left) would otherwise spin: let it pass.
                Err(_) if flag.load(Ordering::SeqCst) => break,
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    });
    Ok(Server {
        path: path.to_path_buf(),
        listener: wake_handle,
        stop,
        thread: Some(thread),
        requests,
    })
}

fn answer(daemon: &Daemon, stream: UnixStream) -> std::io::Result<()> {
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    let resp = match serde_json::from_str::<Request>(&line) {
        Ok(req) => daemon.handle_control_request(req),
        Err(e) => Response::Error(format!("bad request: {e}")),
    };
    let mut out = &stream;
    writeln!(out, "{}", serde_json::to_string(&resp).expect("serialises"))
}

impl Server {
    /// Block the calling thread for as long as the server runs.
    pub fn wait(mut self) {
        if let Some(t) = self.thread.take() {
            #[allow(
                clippy::let_underscore_must_use,
                reason = "teardown: a panicked server thread has nothing left to report"
            )]
            let _ = t.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // The server thread is blocked in accept. On Linux shutting the socket down ends that
        // wait; elsewhere a connection of its own does, if the socket file is still there.
        // SAFETY: the descriptor is open for as long as `self.listener` is.
        unsafe {
            libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RD);
        }
        #[allow(
            clippy::let_underscore_must_use,
            reason = "teardown: if nobody can connect, the thread is not blocked on the socket"
        )]
        let _ = UnixStream::connect(&self.path);
        if let Some(t) = self.thread.take() {
            #[allow(
                clippy::let_underscore_must_use,
                reason = "teardown: a panicked server thread has nothing left to report"
            )]
            let _ = t.join();
        }
        // Nobody may hold the daemon once this returns: the next one opens its database.
        let open = self.requests.open.lock().unwrap();
        for stream in open.values() {
            // Ends the wait for a client that has not said what it wants.
            #[allow(
                clippy::let_underscore_must_use,
                reason = "teardown: the client may have hung up"
            )]
            let _ = stream.shutdown(Shutdown::Read);
        }
        let (open, waited) = self
            .requests
            .ended
            .wait_timeout_while(open, REQUESTS_END_WITHIN, |open| !open.is_empty())
            .unwrap();
        if waited.timed_out() {
            eprintln!("startfs: stopping with {} requests under way", open.len());
        }
        drop(open);
        #[allow(
            clippy::let_underscore_must_use,
            reason = "teardown: the socket file may already be gone"
        )]
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Why a reply was not the one the request expects: the daemon refused, or it
/// answered with something else.
fn unexpected(reply: Response) -> Error {
    match reply {
        Response::Error(e) => Error::Remote(e),
        other => Error::UnexpectedResponse(Box::new(other)),
    }
}

/// Client side of the control interface, used by the CLI and the harness.
#[derive(Debug, Clone)]
pub struct Client {
    socket: PathBuf,
}

impl Client {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    pub fn call(&self, req: &Request) -> Result<Response, Error> {
        let io = |source: std::io::Error| Error::DaemonUnreachable {
            socket: self.socket.clone(),
            source,
        };
        let mut stream = UnixStream::connect(&self.socket).map_err(io)?;
        writeln!(
            stream,
            "{}",
            serde_json::to_string(req).expect("serialises")
        )
        .map_err(io)?;
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).map_err(io)?;
        serde_json::from_str(&line).map_err(Error::BadResponse)
    }

    /// Create a plain (unencrypted) filesystem; returns the join token. `startfs create`
    /// goes through [`Self::create_filesystem`], where encryption is opt-in.
    pub fn create(&self, name: &str, copies: u32) -> Result<String, Error> {
        Ok(self.create_filesystem(name, copies, false)?.0)
    }

    /// Create a filesystem; returns the join token and, if encrypted, the recovery key.
    pub fn create_filesystem(
        &self,
        name: &str,
        copies: u32,
        encrypt: bool,
    ) -> Result<(String, Option<String>), Error> {
        match self.call(&Request::Create {
            name: name.into(),
            copies,
            encrypt,
        })? {
            Response::Created {
                token,
                recovery_key,
            } => Ok((token, recovery_key)),
            other => Err(unexpected(other)),
        }
    }

    /// A new recovery key for the encrypted filesystem this node belongs to.
    pub fn recovery_key(&self) -> Result<String, Error> {
        match self.call(&Request::RecoveryKey)? {
            Response::RecoveryKey { key } => Ok(key),
            other => Err(unexpected(other)),
        }
    }

    /// Join the filesystem a token names.
    pub fn join(&self, token: &str, offer_bytes: Option<u64>) -> Result<(), Error> {
        self.join_at(token, offer_bytes, "")
    }

    /// Join the filesystem a token names, declaring this node's site.
    pub fn join_at(&self, token: &str, offer_bytes: Option<u64>, site: &str) -> Result<(), Error> {
        self.join_as(token, offer_bytes, site, false)
    }

    /// Join the filesystem a token names as a storage-only member.
    pub fn join_storage_only(
        &self,
        token: &str,
        offer_bytes: Option<u64>,
        site: &str,
    ) -> Result<(), Error> {
        self.join_as(token, offer_bytes, site, true)
    }

    /// Join an encrypted filesystem (or come back to it on a rebuilt machine) with a recovery key.
    pub fn join_with_key(
        &self,
        token: &str,
        offer_bytes: Option<u64>,
        site: &str,
        recovery_key: &str,
    ) -> Result<(), Error> {
        self.join_keyed(token, offer_bytes, site, false, Some(recovery_key))
    }

    fn join_as(
        &self,
        token: &str,
        offer_bytes: Option<u64>,
        site: &str,
        storage_only: bool,
    ) -> Result<(), Error> {
        self.join_keyed(token, offer_bytes, site, storage_only, None)
    }

    fn join_keyed(
        &self,
        token: &str,
        offer_bytes: Option<u64>,
        site: &str,
        storage_only: bool,
        recovery_key: Option<&str>,
    ) -> Result<(), Error> {
        match self.call(&Request::Join {
            token: token.into(),
            offer_bytes,
            site: site.into(),
            storage_only,
            recovery_key: recovery_key.map(str::to_string),
        })? {
            Response::Joined => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Mint another join token.
    pub fn new_token(&self) -> Result<String, Error> {
        match self.call(&Request::NewToken)? {
            Response::Created { token, .. } => Ok(token),
            other => Err(unexpected(other)),
        }
    }

    /// Mint a join token valid for `ttl` only.
    pub fn new_token_for(&self, ttl: Duration) -> Result<String, Error> {
        match self.call(&Request::NewTokenFor {
            ttl_secs: ttl.as_secs(),
        })? {
            Response::Created { token, .. } => Ok(token),
            other => Err(unexpected(other)),
        }
    }

    /// Revoke a token this node issued.
    pub fn revoke(&self, token: &str) -> Result<(), Error> {
        match self.call(&Request::Revoke {
            token: token.into(),
        })? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Change the space this node offers to the filesystem.
    pub fn set_offer(&self, bytes: u64) -> Result<(), Error> {
        match self.call(&Request::Config {
            offer_bytes: Some(bytes),
            weight_bytes: None,
            copies: None,
            activity: None,
            site: None,
            storage_only: None,
            keep_versions_secs: None,
        })? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Change the share of new copies this node takes, in the units of the offer;
    /// 0 makes it follow the offer again.
    pub fn set_weight(&self, bytes: u64) -> Result<(), Error> {
        match self.call(&Request::Config {
            offer_bytes: None,
            weight_bytes: Some(bytes),
            copies: None,
            activity: None,
            site: None,
            storage_only: None,
            keep_versions_secs: None,
        })? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Give a directory its own number of copies (`None`: back to the filesystem's), on every member.
    pub fn set_dir_copies(&self, path: &str, copies: Option<u32>) -> Result<(), Error> {
        match self.call(&Request::SetDirCopies {
            path: path.into(),
            copies,
        })? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Keep the file or directory at `path` in this node's cache and fetch what it lacks of it
    /// (`keep`), or let it go.
    pub fn keep_local(&self, path: &str, keep: bool) -> Result<crate::fs::KeepReport, Error> {
        match self.call(&Request::KeepLocal {
            path: path.into(),
            keep,
        })? {
            Response::Kept(report) => Ok(report),
            other => Err(unexpected(other)),
        }
    }

    /// Drop what this node's cache holds that is not kept; returns the bytes freed.
    pub fn free_space(&self) -> Result<u64, Error> {
        match self.call(&Request::FreeSpace)? {
            Response::Freed { bytes } => Ok(bytes),
            other => Err(unexpected(other)),
        }
    }

    /// Change the number of copies of every chunk, on every member.
    pub fn set_copies(&self, copies: u32) -> Result<(), Error> {
        match self.call(&Request::Config {
            offer_bytes: None,
            weight_bytes: None,
            copies: Some(copies),
            activity: None,
            site: None,
            storage_only: None,
            keep_versions_secs: None,
        })? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Change how long the filesystem keeps versions, on every member; 0 keeps none.
    pub fn set_keep_versions(&self, secs: u64) -> Result<(), Error> {
        match self.call(&Request::Config {
            offer_bytes: None,
            weight_bytes: None,
            copies: None,
            activity: None,
            site: None,
            storage_only: None,
            keep_versions_secs: Some(secs),
        })? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Declare where this node lives; empty clears it.
    pub fn set_site(&self, site: &str) -> Result<(), Error> {
        match self.call(&Request::Config {
            offer_bytes: None,
            weight_bytes: None,
            copies: None,
            activity: None,
            site: Some(site.into()),
            storage_only: None,
            keep_versions_secs: None,
        })? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Make this node a storage-only member (it holds replicas and never serves the
    /// filesystem), or an ordinary member again.
    pub fn set_storage_only(&self, on: bool) -> Result<(), Error> {
        match self.call(&Request::Config {
            offer_bytes: None,
            weight_bytes: None,
            copies: None,
            activity: None,
            site: None,
            storage_only: Some(on),
            keep_versions_secs: None,
        })? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Switch the activity counters on or off (until the daemon restarts).
    pub fn set_activity(&self, on: bool) -> Result<(), Error> {
        match self.call(&Request::Config {
            offer_bytes: None,
            weight_bytes: None,
            copies: None,
            activity: Some(on),
            site: None,
            storage_only: None,
            keep_versions_secs: None,
        })? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Order the cluster to a release (the latest stable one for `None`).
    pub fn update(&self, release: Option<&str>) -> Result<UpdateReport, Error> {
        self.update_with(release, false)
    }

    /// Like [`update`](Self::update); with `force` every member also restarts when its mount is in use.
    pub fn update_with(&self, release: Option<&str>, force: bool) -> Result<UpdateReport, Error> {
        match self.call(&Request::Update {
            release: release.map(str::to_string),
            force,
        })? {
            Response::Updating(report) => Ok(report),
            other => Err(unexpected(other)),
        }
    }

    /// Reclaim unused chunks on every member now.
    pub fn purge(&self) -> Result<PurgeReport, Error> {
        match self.call(&Request::Purge)? {
            Response::Purged(report) => Ok(report),
            other => Err(unexpected(other)),
        }
    }

    /// This node's activity: recent traffic, tick timings, queues, resources.
    pub fn activity(&self) -> Result<ActivityReport, Error> {
        match self.call(&Request::Activity)? {
            Response::Activity(a) => Ok(*a),
            other => Err(unexpected(other)),
        }
    }

    /// Leave the filesystem once this node's data is safe elsewhere.
    pub fn leave(&self) -> Result<(), Error> {
        match self.call(&Request::Leave)? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Remove a dead member.
    pub fn remove(&self, member: MemberId) -> Result<(), Error> {
        match self.call(&Request::Remove { member })? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Every member's storage figures, fetched from the members themselves now.
    pub fn node_stats(&self) -> Result<Vec<NodeReport>, Error> {
        match self.call(&Request::NodeStats)? {
            Response::NodeStats(rows) => Ok(rows),
            other => Err(unexpected(other)),
        }
    }

    /// Bring the file at `path`, or every file under the directory at `path`,
    /// back to what it held at `at`.
    pub fn restore(&self, path: &str, at: Nanos) -> Result<RestoreReport, Error> {
        match self.call(&Request::Restore {
            path: path.into(),
            at,
        })? {
            Response::Restored(report) => Ok(report),
            other => Err(unexpected(other)),
        }
    }

    /// Like [`Self::restore`], at the instant of the mark `mark`.
    pub fn restore_mark(&self, path: &str, mark: &str) -> Result<RestoreReport, Error> {
        match self.call(&Request::RestoreMark {
            path: path.into(),
            mark: mark.into(),
        })? {
            Response::Restored(report) => Ok(report),
            other => Err(unexpected(other)),
        }
    }

    /// Name the current instant, on every member.
    pub fn mark_create(&self, name: &str) -> Result<MarkInfo, Error> {
        match self.call(&Request::MarkCreate { name: name.into() })? {
            Response::Mark(m) => Ok(m),
            other => Err(unexpected(other)),
        }
    }

    /// Remove a mark, on every member.
    pub fn mark_delete(&self, name: &str) -> Result<(), Error> {
        match self.call(&Request::MarkDelete { name: name.into() })? {
            Response::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// The marks, oldest first.
    pub fn marks(&self) -> Result<Vec<MarkInfo>, Error> {
        match self.call(&Request::Marks)? {
            Response::Marks(m) => Ok(m),
            other => Err(unexpected(other)),
        }
    }

    /// The versions of the file at `path`, oldest first.
    pub fn history(&self, path: &str) -> Result<Vec<VersionInfo>, Error> {
        match self.call(&Request::History { path: path.into() })? {
            Response::History(v) => Ok(v),
            other => Err(unexpected(other)),
        }
    }

    pub fn status(&self) -> Result<Status, Error> {
        match self.call(&Request::Status)? {
            Response::Status(s) => Ok(*s),
            other => Err(unexpected(other)),
        }
    }
}
