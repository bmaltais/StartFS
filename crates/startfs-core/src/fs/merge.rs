//! Merging operation logs into the visible tree.
//!
//! Every log entry is folded into per-object registers that do not depend on
//! arrival order; the visible tree is then rebuilt from those registers, so
//! all nodes holding the same entries show the same tree.

use super::*;
use crate::oplog::{StateChunk, StatePin, covers};
use redb::ReadableTableMetadata;
use std::borrow::Cow;
use std::collections::btree_map::Entry as Slot;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// One recorded state of an object.
#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Version {
    pub(super) hlc: Hlc,
    pub(super) base: Option<Hlc>,
    pub(super) size: u64,
    pub(super) mode: u32,
    pub(super) mtime: Nanos,
    pub(super) xattrs: BTreeMap<String, Vec<u8>>,
    pub(super) content: Content,
}

/// Where a name lives: when it got there, the parent directory and the name.
pub(super) type Loc = (Hlc, Ino, String);

/// Merge registers for one name of an object.
#[derive(Serialize, Deserialize, Clone, Default)]
pub(super) struct Name {
    /// Latest create, link or rename of this name.
    pub(super) loc: Option<Loc>,
    /// Latest unlink of this name.
    pub(super) del: Option<Hlc>,
    /// Latest write made while this name was live and not known to be unlinked.
    seen: Option<Hlc>,
}

impl Name {
    /// A name is live while it has been placed, or written through by someone
    /// who had not seen it unlinked, since it was last unlinked.
    fn alive(&self) -> bool {
        self.loc.as_ref().is_some_and(|l| {
            self.del
                .is_none_or(|d| l.0 > d || self.seen.is_some_and(|s| s > d))
        })
    }

    fn place(&mut self, at: Hlc, parent: Ino, name: &str) {
        if self.loc.as_ref().is_none_or(|l| l.0 < at) {
            self.loc = Some((at, parent, name.to_string()));
        }
    }

    fn join(&mut self, other: Name) {
        if other.loc.as_ref().map(|l| l.0) > self.loc.as_ref().map(|l| l.0) {
            self.loc = other.loc;
        }
        self.del = self.del.max(other.del);
        self.seen = self.seen.max(other.seen);
    }
}

/// Merge registers for one object.
#[derive(Serialize, Deserialize, Clone, Default)]
pub(super) struct Object {
    pub(super) kind: Option<FileKind>,
    /// The names, by the stamp of the op that made each (`Hlc::ZERO` for the
    /// one a conflict copy gets when it is renamed or removed).
    pub(super) names: BTreeMap<Hlc, Name>,
    /// Versions nothing else is derived from.
    heads: Vec<Version>,
    /// Stamps of versions that something else is derived from. Their content
    /// lives on in the history table (see [`Tables::retire`]).
    superseded: Vec<Hlc>,
}

impl Object {
    /// Fold another node's register for the same object into this one.
    /// Returns the heads that the other's supersede.
    fn join(&mut self, other: Object) -> Vec<Version> {
        self.kind = self.kind.or(other.kind);
        for (slot, n) in other.names {
            self.names.entry(slot).or_default().join(n);
        }
        for s in other.superseded {
            if !self.superseded.contains(&s) {
                self.superseded.push(s);
            }
        }
        for h in other.heads {
            if !self.heads.iter().any(|x| x.hlc == h.hlc) {
                self.heads.push(h);
            }
        }
        let (heads, dropped): (Vec<Version>, Vec<Version>) = std::mem::take(&mut self.heads)
            .into_iter()
            .partition(|h| !self.superseded.contains(&h.hlc));
        self.heads = heads;
        dropped
    }

    /// The live names.
    fn live(&self) -> Vec<(Hlc, &Loc)> {
        self.names
            .iter()
            .filter(|(_, n)| n.alive())
            .filter_map(|(slot, n)| Some((*slot, n.loc.as_ref()?)))
            .collect()
    }

    /// Where the most recently placed name is, live or not.
    pub(super) fn home(&self) -> Option<(Hlc, &Loc)> {
        self.names
            .iter()
            .filter_map(|(slot, n)| Some((*slot, n.loc.as_ref()?)))
            .max_by_key(|(_, l)| l.0)
    }

    /// Where to show the object: its live names, or for a directory that a
    /// live object needs to sit in, the place it last was.
    fn placements(&self) -> Vec<(Hlc, &Loc)> {
        let live = self.live();
        if live.is_empty() {
            self.home().into_iter().collect()
        } else {
            live
        }
    }

    /// Whether any of its names has been unlinked.
    fn unlinked(&self) -> bool {
        self.names.values().any(|n| n.del.is_some())
    }

    pub(super) fn winner(&self) -> Option<&Version> {
        self.heads.iter().max_by_key(|v| v.hlc)
    }
    pub(super) fn alive(&self) -> bool {
        !self.live().is_empty()
    }
    /// When the object ended: the last unlink of its names, once none is live.
    pub(super) fn death(&self) -> Option<Hlc> {
        if self.alive() {
            return None;
        }
        self.names.values().filter_map(|n| n.del).max()
    }
}

/// What a peer needs to catch up with our log.
pub enum CatchUp {
    Entries(Vec<Entry>),
    /// What the peer misses was compacted away: only a state transfer
    /// ([`LocalFs::state_start`]) brings it on.
    Compacted {
        /// Per origin, what was compacted away here: all a state transfer is needed for.
        below: Frontier,
    },
}

/// What this node remembers of the state transfers it is taking in, by encoded pin.
#[derive(Default)]
pub(super) struct Transfers {
    /// Recorded in [`TRANSFERS`] by this run.
    recorded: HashSet<Vec<u8>>,
    /// Some of what their chunks said may be missing here: an earlier run took some of
    /// them, or one failed to apply. Their last chunk does not move this node on.
    pub(super) suspect: HashSet<Vec<u8>>,
}

/// An unresolved conflict copy, as shown by `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictCopy {
    /// Where the copy lives in the filesystem.
    pub path: String,
}

/// Bookkeeping for a conflict copy in the tree.
#[derive(Serialize, Deserialize)]
struct ConflictRec {
    path: String,
    /// The directory entry that shows it.
    entry: (Ino, String),
    /// The directory and name the copy is named after: the name it lost, or
    /// the name of the object it was saved from.
    base: (Ino, String),
    /// For a copy of an older version: the version it was saved from.
    seed: Option<Hlc>,
}

/// `report.txt` saved from node 3 at 2023-11-14T22:13:30Z becomes
/// `report (conflict from node3 20231114-221330).txt`.
fn conflict_name(name: &str, from: Hlc) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    format!(
        "{stem} (conflict from node{} {}){ext}",
        from.node,
        stamp(from.wall)
    )
}

/// `YYYYMMDD-HHMMSS` in UTC.
pub(super) fn stamp(wall: Nanos) -> String {
    let secs = wall / 1_000_000_000;
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (proleptic Gregorian), after Howard Hinnant.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Stable inode number of the conflict copy of `of`'s version stamped `from`.
fn conflict_ino(of: Ino, from: Hlc) -> Ino {
    let mut h = blake3::Hasher::new();
    h.update(&of.to_le_bytes());
    h.update(&from.wall.to_le_bytes());
    h.update(&from.counter.to_le_bytes());
    h.update(&from.node.0.to_le_bytes());
    let raw: [u8; 8] = h.finalize().as_bytes()[..8].try_into().expect("8 bytes");
    u64::from_le_bytes(raw) | (1 << 63)
}

const LOST_FOUND: &str = "lost+found";

/// Objects [`Tables::purge_settled`] holds at once.
const PURGE_BATCH: usize = 1024;

/// Stable inode number of the `lost+found` directory that cycle-breaking adds.
pub(super) fn lost_found_ino() -> Ino {
    let raw: [u8; 8] = blake3::hash(LOST_FOUND.as_bytes()).as_bytes()[..8]
        .try_into()
        .expect("8 bytes");
    u64::from_le_bytes(raw) | (1 << 63)
}

/// Whether the merge made the inode number up (a conflict copy or `lost+found`)
/// rather than an object's own entries.
pub(super) fn made_up(ino: Ino) -> bool {
    ino & (1 << 63) != 0
}

pub(super) fn enc<T: Serialize>(v: &T) -> Vec<u8> {
    postcard::to_stdvec(v).expect("serialises")
}

pub(super) fn dec<'a, T: Deserialize<'a>>(raw: &'a [u8]) -> FsResult<T> {
    postcard::from_bytes(raw).map_err(|e| FsError::Io(format!("bad record: {e}")))
}

impl Tables<'_> {
    /// Forget what only matters while some member might not have seen it:
    /// superseded versions, and objects that are deleted, once their versions
    /// are past the window (`window` nanoseconds before `now`). Safe only when every
    /// member holds the whole log. Conflict copies keep their records: a
    /// deleted one is how the tree remembers it was resolved.
    pub(super) fn purge_settled(&mut self, now: Nanos, window: Nanos) -> FsResult<()> {
        // A batch at a time: the table cannot be changed while it is being read, and all
        // of it does not fit a small machine's memory (see PURGE_BATCH).
        let mut from = 0;
        loop {
            let mut batch = Vec::with_capacity(PURGE_BATCH);
            for row in self.objects.range(from..).map_err(db)?.take(PURGE_BATCH) {
                let (k, v) = row.map_err(db)?;
                batch.push((k.value(), v.value().to_vec()));
            }
            let Some(&(last, _)) = batch.last() else {
                return Ok(());
            };
            for (ino, raw) in batch {
                if !made_up(ino) {
                    self.purge_object(ino, &raw, now, window)?;
                }
            }
            let Some(next) = last.checked_add(1) else {
                return Ok(());
            };
            from = next;
        }
    }

    /// [`Self::purge_settled`] for the object recorded as `raw`.
    fn purge_object(&mut self, ino: Ino, raw: &[u8], now: Nanos, window: Nanos) -> FsResult<()> {
        let mut o: Object = dec(raw)?;
        if o.kind.is_none() || !o.alive() {
            // A deleted file is found by its last path while its versions are kept.
            if !self.keeps_versions(ino, &o, now, window)? {
                self.objects.remove(ino).map_err(db)?;
                self.forget_versions(ino)?;
            }
        } else {
            // Nobody can still be told about a removed name.
            let keep_dead = !o.names.values().any(Name::alive);
            o.names.retain(|_, n| keep_dead || n.alive());
            o.superseded.clear();
            if enc(&o) != raw {
                self.put_object(ino, &o)?;
            }
        }
        Ok(())
    }

    pub(super) fn object(&self, ino: Ino) -> FsResult<Object> {
        match self.objects.get(ino).map_err(db)? {
            Some(g) => dec(g.value()),
            None => Ok(Object::default()),
        }
    }
    fn put_object(&mut self, ino: Ino, o: &Object) -> FsResult<()> {
        self.objects.insert(ino, enc(o).as_slice()).map_err(db)?;
        Ok(())
    }

    /// Add a version to an object. The head it is derived from is replaced,
    /// and kept in the history table as replaced by it.
    fn add_version(&mut self, ino: Ino, o: &mut Object, v: Version) -> FsResult<()> {
        if let Some(b) = v.base {
            if let Some(pos) = o.heads.iter().position(|h| h.hlc == b) {
                let old = o.heads.remove(pos);
                self.retire(ino, old, v.hlc)?;
            } else {
                self.replaced_by(ino, b, v.hlc)?;
            }
            if !o.superseded.contains(&b) {
                o.superseded.push(b);
            }
        }
        if o.superseded.contains(&v.hlc) {
            // Arrived after a version derived from it.
            let until = self.successor(ino, o, v.hlc)?.unwrap_or(v.hlc);
            self.retire(ino, v, until)?;
        } else if !o.heads.iter().any(|h| h.hlc == v.hlc) {
            o.heads.push(v);
        }
        Ok(())
    }

    /// The earliest version of `ino` derived from the one stamped `of`.
    fn successor(&self, ino: Ino, o: &Object, of: Hlc) -> FsResult<Option<Hlc>> {
        let mut first = o
            .heads
            .iter()
            .filter(|h| h.base == Some(of))
            .map(|h| h.hlc)
            .min();
        for past in self.versions_of(ino)? {
            if past.version.base == Some(of) {
                let h = past.version.hlc;
                first = Some(first.map_or(h, |f| f.min(h)));
            }
        }
        Ok(first)
    }
    /// The records of the entries showing `ino` as a conflict: one for each
    /// name of a hardlinked file that lost a collision.
    fn conflict_recs(&self, ino: Ino) -> FsResult<Vec<ConflictRec>> {
        match self.conflicts.get(ino).map_err(db)? {
            Some(g) => dec(g.value()),
            None => Ok(Vec::new()),
        }
    }
    fn conflict(&self, ino: Ino) -> FsResult<Option<ConflictRec>> {
        Ok(self.conflict_recs(ino)?.into_iter().next())
    }
    /// Forget the conflict record of one name of `ino`, which has gone.
    pub(super) fn drop_conflict(&mut self, ino: Ino, parent: Ino, name: &str) -> FsResult<()> {
        let mut recs = self.conflict_recs(ino)?;
        let before = recs.len();
        recs.retain(|r| r.entry != (parent, name.to_string()));
        if recs.len() != before {
            if recs.is_empty() {
                self.conflicts.remove(ino).map_err(db)?;
            } else {
                self.conflicts
                    .insert(ino, enc(&recs).as_slice())
                    .map_err(db)?;
            }
        }
        Ok(())
    }
    /// The names (object and name) that the entry `(parent, name)` shows. Several
    /// when names of one file landed on one string, or directories of one name
    /// were merged: the entry stands for all of them.
    pub(super) fn slots(&self, parent: Ino, name: &str, shown: Ino) -> FsResult<Vec<(Ino, Hlc)>> {
        match self.names.get((parent, name)).map_err(db)? {
            Some(g) => dec(g.value()),
            None => Ok(vec![(shown, Hlc::ZERO)]),
        }
    }
    pub(super) fn set_slots(
        &mut self,
        parent: Ino,
        name: &str,
        slots: &[(Ino, Hlc)],
    ) -> FsResult<()> {
        self.names
            .insert((parent, name), enc(&slots).as_slice())
            .map_err(db)?;
        Ok(())
    }

    /// Whether a directory only shows because something in it needs the path:
    /// it was removed, and goes once its last entry does.
    pub(super) fn is_ghost(&self, dir: Ino) -> FsResult<bool> {
        Ok(dir != ROOT_INO && {
            let o = self.object(dir)?;
            o.kind == Some(FileKind::Dir) && !o.alive()
        })
    }

    /// Whether a conflict copy is named after `(parent, name)`.
    pub(super) fn copies_at(&self, parent: Ino, name: &str) -> FsResult<bool> {
        for row in self.conflicts.iter().map_err(db)? {
            let recs: Vec<ConflictRec> = dec(row.map_err(db)?.1.value())?;
            if recs.iter().any(|r| r.base.0 == parent && r.base.1 == name) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the object takes part in a name collision, which its newest
    /// version decides: it lost one, or conflict copies are named after its name.
    pub(super) fn collides(&self, ino: Ino) -> FsResult<bool> {
        if self.conflicts.is_empty().map_err(db)? {
            return Ok(false);
        }
        if self.conflicts.get(ino).map_err(db)?.is_some() {
            return Ok(true);
        }
        for (_, loc) in self.object(ino)?.placements() {
            if self.copies_at(loc.1, &loc.2)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the object has versions shown as conflict copies, which take
    /// their names from the object's.
    pub(super) fn has_copies(&self, ino: Ino) -> FsResult<bool> {
        Ok(self.object(ino)?.heads.len() > 1)
    }
    fn next_seq(&self, origin: MemberId) -> FsResult<u64> {
        Ok(self
            .frontier
            .get(origin.0)
            .map_err(db)?
            .map_or(0, |g| g.value()))
    }
}

/// What a rebuild needs of one object. There is one for every live object, so it holds no
/// more than that: an [`Object`]'s registers take several times the memory.
struct Source {
    kind: FileKind,
    /// The newest version.
    version: Option<Version>,
    /// The other heads of a file or symlink, shown as conflict copies.
    losers: Vec<Version>,
    /// Where to show it (see [`Object::placements`]).
    places: Vec<(Hlc, Loc)>,
    /// When its most recently placed name got where it is, and in which directory.
    home: Option<(Hlc, Ino)>,
}

impl Source {
    fn new(kind: FileKind, o: Object) -> Self {
        let places = o
            .placements()
            .into_iter()
            .map(|(slot, loc)| (slot, loc.clone()))
            .collect();
        let home = o.home().map(|(_, l)| (l.0, l.1));
        let newest = o.winner().map(|v| v.hlc);
        let mut version = None;
        let mut losers = Vec::new();
        for head in o.heads {
            if Some(head.hlc) == newest {
                version = Some(head);
            } else if kind != FileKind::Dir {
                losers.push(head);
            }
        }
        Source {
            kind,
            version,
            losers,
            places,
            home,
        }
    }
}

struct Placed<'a> {
    ino: Ino,
    kind: FileKind,
    parent: Ino,
    name: String,
    /// Which of the object's names this is.
    slot: Hlc,
    version: Cow<'a, Version>,
    /// Set for conflict copies of an older version.
    seed: Option<Hlc>,
    /// For those, the directory and name of the object they were saved from.
    base: Option<(Ino, String)>,
    conflict: bool,
}

/// What the tree tables should hold after a rebuild.
#[derive(Default)]
struct Shown {
    inodes: HashMap<Ino, Vec<u8>>,
    dirents: HashMap<(Ino, String), Ino>,
    names: HashMap<(Ino, String), Vec<u8>>,
    conflicts: HashMap<Ino, Vec<u8>>,
}

impl Shown {
    /// Bring the tables to exactly this, writing only the rows that differ: a
    /// rebuild costs disk writes in proportion to what changed, not to the tree.
    fn write(&self, t: &mut Tables<'_>) -> FsResult<()> {
        let mut kept = HashSet::new();
        t.inodes
            .retain(|k, v| {
                let keep = k == ROOT_INO || self.inodes.get(&k).is_some_and(|w| w == v);
                if keep {
                    kept.insert(k);
                }
                keep
            })
            .map_err(db)?;
        for (ino, raw) in self.inodes.iter().filter(|(ino, _)| !kept.contains(*ino)) {
            t.inodes.insert(*ino, raw.as_slice()).map_err(db)?;
        }
        let mut kept = HashSet::new();
        t.dirents
            .retain(|(dir, name), ino| {
                let key = (dir, name.to_string());
                let keep = self.dirents.get(&key) == Some(&ino);
                if keep {
                    kept.insert(key);
                }
                keep
            })
            .map_err(db)?;
        for (key, ino) in self.dirents.iter().filter(|(key, _)| !kept.contains(*key)) {
            t.dirents
                .insert((key.0, key.1.as_str()), *ino)
                .map_err(db)?;
        }
        let mut kept = HashSet::new();
        t.names
            .retain(|(dir, name), raw| {
                let key = (dir, name.to_string());
                let keep = self.names.get(&key).is_some_and(|w| w == raw);
                if keep {
                    kept.insert(key);
                }
                keep
            })
            .map_err(db)?;
        for (key, raw) in self.names.iter().filter(|(key, _)| !kept.contains(*key)) {
            t.names
                .insert((key.0, key.1.as_str()), raw.as_slice())
                .map_err(db)?;
        }
        let mut kept = HashSet::new();
        t.conflicts
            .retain(|k, v| {
                let keep = self.conflicts.get(&k).is_some_and(|w| w == v);
                if keep {
                    kept.insert(k);
                }
                keep
            })
            .map_err(db)?;
        for (ino, raw) in self
            .conflicts
            .iter()
            .filter(|(ino, _)| !kept.contains(*ino))
        {
            t.conflicts.insert(*ino, raw.as_slice()).map_err(db)?;
        }
        Ok(())
    }
}

impl LocalFs {
    /// The content and attributes of an inode as a log snapshot.
    pub(super) fn snapshot(&self, i: &Inode) -> Snapshot {
        Snapshot {
            mode: i.mode,
            mtime: i.mtime,
            xattrs: i.xattrs.clone(),
            content: i.content.clone(),
        }
    }

    /// Record a new state of `ino` (already applied to the visible tree).
    pub(super) fn emit_set(&self, t: &mut Tables<'_>, ino: Ino, i: &Inode) -> FsResult<()> {
        self.emit_set_at(t, ino, i, self.clock.now())
    }

    /// Like [`Self::emit_set`], stamped with the time the change was made
    /// rather than now (a buffered write is committed later than it happened).
    pub(super) fn emit_set_at(
        &self,
        t: &mut Tables<'_>,
        ino: Ino,
        i: &Inode,
        wall: Nanos,
    ) -> FsResult<()> {
        let base = match t.object(ino)?.winner() {
            Some(v) => Some(v.hlc),
            None => t.conflict(ino)?.and_then(|c| c.seed),
        };
        let snap = self.snapshot(i);
        let names = t
            .object(ino)?
            .live()
            .iter()
            .map(|(slot, _)| *slot)
            .collect();
        let op = Op::Set {
            ino,
            base,
            snap,
            names,
        };
        self.emit_at(t, op, wall)?;
        // The newest version decides who keeps a name two objects claim.
        if t.collides(ino)? {
            self.reconcile(t)?;
        }
        Ok(())
    }

    /// Append a local operation to this node's log.
    /// Returns the entry's stamp.
    pub(super) fn emit(&self, t: &mut Tables<'_>, op: Op) -> FsResult<Hlc> {
        self.emit_at(t, op, self.clock.now())
    }

    fn emit_at(&self, t: &mut Tables<'_>, op: Op, wall: Nanos) -> FsResult<Hlc> {
        let origin = self.node();
        let hlc = {
            let mut h = self.hlc.lock().unwrap();
            *h = Hlc::tick(*h, wall, origin);
            *h
        };
        let seq = t.next_seq(origin)?;
        let e = Entry {
            origin,
            seq,
            hlc,
            op,
        };
        self.record(t, &e)?;
        Ok(hlc)
    }

    /// Store an entry in the log and fold it into the registers.
    fn record(&self, t: &mut Tables<'_>, e: &Entry) -> FsResult<()> {
        t.log
            .insert((e.origin.0, e.seq), enc(e).as_slice())
            .map_err(db)?;
        t.frontier.insert(e.origin.0, e.seq + 1).map_err(db)?;
        let hlc = *self.hlc.lock().unwrap();
        t.counters.insert("hlc_wall", hlc.wall).map_err(db)?;
        t.counters
            .insert("hlc_counter", u64::from(hlc.counter))
            .map_err(db)?;
        self.register(t, e)
    }

    fn version(&self, hlc: Hlc, base: Option<Hlc>, snap: &Snapshot) -> Version {
        let size = match &snap.content {
            Content::Inline(b) => b.len() as u64,
            Content::Chunks(refs) => refs.iter().map(|r| u64::from(r.len)).sum(),
        };
        Version {
            hlc,
            base,
            size,
            mode: snap.mode,
            mtime: snap.mtime,
            xattrs: snap.xattrs.clone(),
            content: snap.content.clone(),
        }
    }

    fn register(&self, t: &mut Tables<'_>, e: &Entry) -> FsResult<()> {
        match &e.op {
            Op::Create {
                ino,
                kind,
                parent,
                name,
                snap,
            } => {
                let mut o = t.object(*ino)?;
                o.kind = Some(*kind);
                o.names
                    .entry(e.hlc)
                    .or_default()
                    .place(e.hlc, *parent, name);
                t.add_version(*ino, &mut o, self.version(e.hlc, None, snap))?;
                t.put_object(*ino, &o)
            }
            Op::Set {
                ino,
                base,
                snap,
                names,
            } => {
                let mut o = t.object(*ino)?;
                for slot in names {
                    let n = o.names.entry(*slot).or_default();
                    n.seen = n.seen.max(Some(e.hlc));
                }
                t.add_version(*ino, &mut o, self.version(e.hlc, *base, snap))?;
                t.put_object(*ino, &o)
            }
            Op::Link { ino, parent, name } => {
                let mut o = t.object(*ino)?;
                o.names
                    .entry(e.hlc)
                    .or_default()
                    .place(e.hlc, *parent, name);
                t.put_object(*ino, &o)
            }
            Op::Rename {
                ino,
                slot,
                parent,
                name,
            } => {
                let mut o = t.object(*ino)?;
                o.names
                    .entry(*slot)
                    .or_default()
                    .place(e.hlc, *parent, name);
                t.put_object(*ino, &o)
            }
            Op::Unlink { ino, slot } => {
                let mut o = t.object(*ino)?;
                let n = o.names.entry(*slot).or_default();
                n.del = n.del.max(Some(e.hlc));
                t.put_object(*ino, &o)
            }
        }
    }

    /// What a peer holding `have` needs to catch up: the entries it lacks, or,
    /// when some of those were compacted away, where to start a state transfer.
    pub fn catch_up(&self, have: &Frontier, limit: usize) -> FsResult<CatchUp> {
        let upto = self.durable_frontier();
        self.run(false, |t| {
            let mut below = Frontier::new();
            for row in t.logbase.iter().map_err(db)? {
                let (origin, base) = row.map_err(db)?;
                below.insert(MemberId(origin.value()), base.value());
            }
            if covers(have, &below) {
                Ok(CatchUp::Entries(Self::entries_in(t, have, &upto, limit)?))
            } else {
                Ok(CatchUp::Compacted { below })
            }
        })
    }

    /// Where a state transfer that starts now stands.
    pub fn state_start(&self) -> FsResult<StatePin> {
        // The state sent is all we hold: it has to be durable first.
        self.sync()?;
        self.run(false, |t| self.state_pin(t))
    }

    /// Where a state transfer starts: our frontier and clock right now.
    fn state_pin(&self, t: &Tables<'_>) -> FsResult<StatePin> {
        let mut frontier = Frontier::new();
        for row in t.frontier.iter().map_err(db)? {
            let (k, v) = row.map_err(db)?;
            frontier.insert(MemberId(k.value()), v.value());
        }
        Ok(StatePin {
            frontier,
            hlc: *self.hlc.lock().unwrap(),
        })
    }

    /// The next piece of a state transfer: our merge registers after `after`
    /// (from the first when `None`), up to about `max_bytes` encoded, cut on
    /// object boundaries (one object over the bound goes whole).
    pub fn state_chunk(
        &self,
        pin: &StatePin,
        after: Option<Ino>,
        max_bytes: usize,
    ) -> FsResult<StateChunk> {
        self.run(false, |t| {
            let from = after.map_or(0, |a| a + 1);
            let mut objects = Vec::new();
            let mut versions = Vec::new();
            let mut bytes = 0;
            let mut last = true;
            for row in t.objects.range(from..).map_err(db)? {
                let (k, v) = row.map_err(db)?;
                let ino = k.value();
                let past = t.raw_versions_of(ino)?;
                let size = std::mem::size_of::<Ino>()
                    + v.value().len()
                    + past
                        .iter()
                        .map(|p| std::mem::size_of::<Ino>() + p.len())
                        .sum::<usize>();
                if !objects.is_empty() && bytes + size > max_bytes {
                    last = false;
                    break;
                }
                bytes += size;
                objects.push((ino, v.value().to_vec()));
                versions.extend(past.into_iter().map(|p| (ino, p)));
            }
            Ok(StateChunk {
                pin: pin.clone(),
                objects,
                versions,
                last,
            })
        })
    }

    /// Join a chunk of a peer's merge state into ours. With the last chunk,
    /// carry on from where the peer's log stood. Returns whether this moved
    /// us forward. Earlier chunks leave our frontier alone, so a transfer that
    /// breaks off never claims history we do not hold.
    ///
    /// Invariant: our frontier takes a transfer's pin only in a commit that has
    /// everything its chunks said, or follows the commits that have. The chunks
    /// before the last are committed lazily, so a crash can lose them while the
    /// sender carries on. So the first chunk of a pin is committed durably, with
    /// the pin recorded, and the last chunk of a pin that an earlier run recorded
    /// does not move us on. That is refused once: the sender has then finished,
    /// and what it sends next for the pin starts from the first object.
    ///
    /// Only rows that change are written: a member back after a long absence holds
    /// most of what it is sent, several times over when several members send.
    pub fn apply_state_chunk(&self, chunk: &StateChunk) -> FsResult<bool> {
        // We hold every entry this state was made of, durably, and a durable frontier
        // never goes back: nothing of the transfer is news, now or after a crash.
        if covers(&self.durable_frontier(), &chunk.pin.frontier) {
            return Ok(false);
        }
        let pin = enc(&chunk.pin);
        let (first, suspect) = {
            let t = self.transfers.lock().unwrap();
            (!t.recorded.contains(&pin), t.suspect.contains(&pin))
        };
        let durability = if first || chunk.last {
            Durability::Immediate
        } else {
            Durability::None
        };
        let applied = self.commit_if(durability, true, |t| {
            let mut changed = false;
            if first {
                t.transfers.insert(pin.as_slice(), ()).map_err(db)?;
                changed = true;
            }
            changed |= Self::join_state(t, chunk)?;
            if !chunk.last {
                return Ok(((false, Vec::new()), changed));
            }
            if suspect {
                t.transfers.remove(pin.as_slice()).map_err(db)?;
                return Ok(((false, vec![pin.clone()]), true));
            }
            let ahead = self.move_to_pin(t, &chunk.pin)?;
            // Nothing more is to be learnt from the transfers we have now passed.
            let held = read_frontier(t)?;
            let mut done = Vec::new();
            for row in t.transfers.iter().map_err(db)? {
                let key = row.map_err(db)?.0.value().to_vec();
                if covers(&held, &dec::<StatePin>(&key)?.frontier) {
                    done.push(key);
                }
            }
            for key in &done {
                t.transfers.remove(key.as_slice()).map_err(db)?;
            }
            Ok(((ahead, done), true))
        });
        let mut transfers = self.transfers.lock().unwrap();
        match applied {
            Ok((ahead, forgotten)) => {
                transfers.recorded.insert(pin);
                for key in forgotten {
                    transfers.recorded.remove(&key);
                    transfers.suspect.remove(&key);
                }
                Ok(ahead)
            }
            Err(e) => {
                transfers.suspect.insert(pin);
                Err(e)
            }
        }
    }

    /// Join the objects and versions of `chunk`; whether anything changed.
    fn join_state(t: &mut Tables<'_>, chunk: &StateChunk) -> FsResult<bool> {
        let mut changed = false;
        for (ino, raw) in &chunk.versions {
            changed |= t.join_version(*ino, raw)?;
        }
        for (ino, raw) in &chunk.objects {
            let held = t.objects.get(*ino).map_err(db)?.map(|g| g.value().to_vec());
            let mut o: Object = match &held {
                Some(raw) => dec(raw)?,
                None => Object::default(),
            };
            for old in o.join(dec(raw)?) {
                // The sender's history rows, joined above, say when the version ended. With
                // no successor known here (the one that replaced it was too short-lived to
                // be kept, so it has no row) a stand-in "ended when it began" would win
                // over the sender's row, since the earliest end is kept, and the version
                // would be forgotten. Leave it to the rows: one that never arrives was not
                // kept at the sender either.
                if let Some(until) = t.successor(*ino, &o, old.hlc)? {
                    changed |= t.retire(*ino, old, until)?;
                }
            }
            if held != Some(enc(&o)) {
                t.put_object(*ino, &o)?;
                changed = true;
            }
        }
        Ok(changed)
    }

    /// Carry on from where the sender of a transfer stood; whether that is further on.
    fn move_to_pin(&self, t: &mut Tables<'_>, pin: &StatePin) -> FsResult<bool> {
        let mut ahead = false;
        for (origin, next) in &pin.frontier {
            if t.next_seq(*origin)? < *next {
                ahead = true;
                // Entries below it are folded into the state we are given.
                t.log
                    .retain_in((origin.0, 0)..(origin.0, *next), |_, _| false)
                    .map_err(db)?;
                t.frontier.insert(origin.0, *next).map_err(db)?;
                t.logbase.insert(origin.0, *next).map_err(db)?;
            }
        }
        {
            let mut h = self.hlc.lock().unwrap();
            *h = Hlc::observe(*h, pin.hlc, self.clock.now());
            t.counters.insert("hlc_wall", h.wall).map_err(db)?;
            t.counters
                .insert("hlc_counter", u64::from(h.counter))
                .map_err(db)?;
        }
        self.settle(t)?;
        Ok(ahead)
    }

    /// What this node holds of every node's log.
    pub fn frontier(&self) -> FsResult<Frontier> {
        self.run(false, |t| read_frontier(t))
    }

    /// Entries a peer holding `have` lacks, in per-origin order, at most `limit`.
    fn entries_in(
        t: &Tables<'_>,
        have: &Frontier,
        upto: &Frontier,
        limit: usize,
    ) -> FsResult<Vec<Entry>> {
        let mut out = Vec::new();
        for row in t.frontier.iter().map_err(db)? {
            let origin = MemberId(row.map_err(db)?.0.value());
            let from = have.get(&origin).copied().unwrap_or(0);
            let end = upto.get(&origin).copied().unwrap_or(0);
            if from >= end {
                continue;
            }
            for row in t.log.range((origin.0, from)..(origin.0, end)).map_err(db)? {
                if out.len() >= limit {
                    return Ok(out);
                }
                out.push(dec(row.map_err(db)?.1.value())?);
            }
        }
        Ok(out)
    }

    /// Apply entries received from a peer; returns how many were new.
    ///
    /// Each entry is carried into the visible tree by touching only the rows
    /// of the object it changed ([`Self::patch_tree`]); one that the patch
    /// cannot place with certainty (a name collision, a directory that moves,
    /// a hard link) leaves the tree to a full [`Self::reconcile`], which
    /// every entry still ends in if any one needed it.
    ///
    /// Peers pass on each other's entries, so most batches a member receives hold only
    /// entries it has; such a batch returns before opening a write transaction. The commit
    /// is lazy: [`Self::sync_applied_logged`] makes the entries durable in groups, and until
    /// then they lie beyond [`Self::durable_frontier`], which is all peers are told of.
    pub fn apply_remote(&self, entries: &[Entry]) -> FsResult<usize> {
        // An entry applies only at its origin's next sequence number, which only an
        // applied entry moves: if none is at it now, none would apply.
        let frontier = self.frontier()?;
        if !entries
            .iter()
            .any(|e| e.seq == frontier.get(&e.origin).copied().unwrap_or(0))
        {
            return Ok(0);
        }
        // Lazy: peers are told of the entries only once a durable commit holds them.
        self.commit_as(true, Durability::None, true, |t| {
            let mut applied = 0;
            let mut full = t.counters.get(STALE).map_err(db)?.is_some();
            for e in entries {
                if e.seq != t.next_seq(e.origin)? {
                    continue; // duplicate, or a gap the peer will fill in order
                }
                {
                    let mut h = self.hlc.lock().unwrap();
                    *h = Hlc::observe(*h, e.hlc, self.clock.now());
                }
                let ino = match &e.op {
                    Op::Create { ino, .. }
                    | Op::Set { ino, .. }
                    | Op::Link { ino, .. }
                    | Op::Rename { ino, .. }
                    | Op::Unlink { ino, .. } => *ino,
                };
                let before = if full {
                    None
                } else {
                    self.tree_reads.fetch_add(1, Ordering::Relaxed);
                    Some((t.object(ino)?, t.collides(ino)?))
                };
                self.record(t, e)?;
                applied += 1;
                if let Some((old, collided)) = before {
                    full = !self.patch_tree(t, ino, &old, collided)?;
                }
            }
            if full && applied > 0 {
                self.settle(t)?;
            }
            Ok(applied)
        })
    }

    /// Whether `dir` can take a name without the tree around it changing: the
    /// root, or a live directory that shows.
    fn plain_dir(&self, t: &Tables<'_>, dir: Ino) -> FsResult<bool> {
        if dir == ROOT_INO {
            return Ok(true);
        }
        if t.dir(dir).is_err() {
            return Ok(false);
        }
        self.tree_reads.fetch_add(1, Ordering::Relaxed);
        let o = t.object(dir)?;
        Ok(o.kind == Some(FileKind::Dir) && o.alive())
    }

    /// Bring the tree rows of one object up to date after an entry changed it
    /// from `old`, the way [`Self::reconcile`] would show it. Returns false,
    /// having written nothing, when the change could reach beyond the object's
    /// own rows, which only a rebuild settles.
    fn patch_tree(
        &self,
        t: &mut Tables<'_>,
        ino: Ino,
        old: &Object,
        collided: bool,
    ) -> FsResult<bool> {
        self.tree_reads.fetch_add(1, Ordering::Relaxed);
        let new = t.object(ino)?;
        let Some(kind) = new.kind else {
            return Ok(false);
        };
        if collided || t.collides(ino)? || old.kind.is_some_and(|k| k != kind) {
            return Ok(false);
        }
        let is_dir = kind == FileKind::Dir;
        let (before, after) = (Self::shown_names(old), Self::shown_names(&new));
        if before.len() > 1 || after.len() > 1 {
            return Ok(false); // a hard link: its link count and parent follow all its names
        }
        if is_dir {
            // A directory may only appear, or change its attributes where it
            // is: moving or removing one reaches its children, conflict paths
            // and cycles.
            let appears = old.kind.is_none();
            if after.is_empty() || (!appears && before != after) {
                return Ok(false);
            }
            // Objects placed in a directory not known yet hide until it is.
            if appears && t.counters.get(UNREACHED).map_err(db)?.is_some() {
                return Ok(false);
            }
        } else if old.heads.len() > 1 || new.heads.len() > 1 {
            return Ok(false); // conflict copies take their names from the object's
        }
        if let Some((_, loc)) = before.first()
            && (!self.plain_dir(t, loc.1)? || t.entry(loc.1, &loc.2)? != Some(ino))
        {
            return Ok(false);
        }
        if let Some((_, loc)) = after.first() {
            let taken = t.entry(loc.1, &loc.2)?.is_some_and(|other| other != ino);
            if taken || !self.plain_dir(t, loc.1)? || t.copies_at(loc.1, &loc.2)? {
                return Ok(false);
            }
        }
        if before.first().map(|(_, l)| (l.1, &l.2)) != after.first().map(|(_, l)| (l.1, &l.2))
            && let Some((_, loc)) = before.first()
        {
            t.dirents.remove((loc.1, loc.2.as_str())).map_err(db)?;
            t.names.remove((loc.1, loc.2.as_str())).map_err(db)?;
        }
        match (after.first(), new.winner()) {
            (Some((slot, loc)), Some(v)) => {
                let inode = Inode {
                    kind,
                    mode: v.mode,
                    nlink: if is_dir { 2 } else { 1 },
                    size: v.size,
                    mtime: v.mtime,
                    ctime: v.mtime,
                    parent: loc.1,
                    content: v.content.clone(),
                    xattrs: v.xattrs.clone(),
                };
                let raw = encode(&inode);
                let same = t
                    .inodes
                    .get(ino)
                    .map_err(db)?
                    .is_some_and(|g| g.value() == raw.as_slice());
                if !same {
                    t.inodes.insert(ino, raw.as_slice()).map_err(db)?;
                }
                t.dirents.insert((loc.1, loc.2.as_str()), ino).map_err(db)?;
                t.set_slots(loc.1, &loc.2, &[(ino, *slot)])?;
            }
            _ => {
                if !before.is_empty() {
                    t.inodes.remove(ino).map_err(db)?;
                }
            }
        }
        Ok(true)
    }

    /// The names a directory listing shows for the object, when it shows at all
    /// (a directory only kept for what is in it is not told apart: callers
    /// treat a directory with none as beyond a patch).
    fn shown_names(o: &Object) -> Vec<(Hlc, Loc)> {
        if o.kind.is_none() || o.winner().is_none() {
            return Vec::new();
        }
        o.live().into_iter().map(|(s, l)| (s, l.clone())).collect()
    }

    /// Rebuild the visible tree from the registers, whatever its state.
    pub fn rebuild_tree(&self) -> FsResult<()> {
        self.run(true, |t| self.reconcile(t))
    }

    /// Start a batch of peer messages: applying their entries records them but
    /// leaves rebuilding the tree to [`Self::end_batch`], which does it once.
    /// Peers only see the log, so nothing leaves the node on a stale tree.
    pub fn begin_batch(&self) {
        self.batching.store(true, Ordering::SeqCst);
    }

    /// End a batch: rebuild the tree if entries were applied during it.
    pub fn end_batch(&self) -> FsResult<()> {
        self.batching.store(false, Ordering::SeqCst);
        if !self.stale.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.run(true, |t| {
            if t.counters.get(STALE).map_err(db)?.is_some() {
                self.reconcile(t)?;
            }
            Ok(())
        })?;
        self.stale.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Bring the tree up to date with the objects, or note that it is stale
    /// (durably, so a crash before [`Self::end_batch`] is repaired at open).
    fn settle(&self, t: &mut Tables<'_>) -> FsResult<()> {
        if self.batching.load(Ordering::SeqCst) {
            t.counters.insert(STALE, 1).map_err(db)?;
            self.stale.store(true, Ordering::SeqCst);
            Ok(())
        } else {
            self.reconcile(t)
        }
    }

    /// How many objects were read so far to keep the tree up to date with
    /// peers' entries: what that costs follows this, not the entries' bytes.
    pub fn tree_objects_read(&self) -> u64 {
        self.tree_reads.load(Ordering::Relaxed)
    }

    /// Conflict copies currently in the tree.
    pub fn conflicts(&self) -> FsResult<Vec<ConflictCopy>> {
        self.run(false, |t| {
            let mut out = Vec::new();
            for row in t.conflicts.iter().map_err(db)? {
                let recs: Vec<ConflictRec> = dec(row.map_err(db)?.1.value())?;
                out.extend(recs.into_iter().map(|r| ConflictCopy { path: r.path }));
            }
            out.sort_by(|a, b| a.path.cmp(&b.path));
            Ok(out)
        })
    }

    /// Concurrent renames can leave directories pointing at each other, out of
    /// reach of the root. In each such cycle the directory whose location
    /// changed last gives way: it moves, with its subtree, to `lost+found`.
    fn break_cycles(sources: &BTreeMap<Ino, Source>, placed: &mut Vec<Placed<'_>>) {
        let dirs: HashMap<Ino, usize> = placed
            .iter()
            .enumerate()
            .filter(|(_, p)| p.kind == FileKind::Dir && !p.conflict)
            .map(|(i, p)| (p.ino, i))
            .collect();
        let moved_at = |i: usize| sources[&placed[i].ino].home.map(|(at, _)| at);
        // 0 = unvisited, 1 = on the current walk, 2 = done.
        let mut state: HashMap<Ino, u8> = HashMap::new();
        let mut losers: Vec<usize> = Vec::new();
        for &start in dirs.keys() {
            let mut walk = Vec::new();
            let mut cur = start;
            loop {
                match state.get(&cur).copied().unwrap_or(0) {
                    0 => {
                        state.insert(cur, 1);
                        walk.push(cur);
                        match dirs.get(&cur).map(|&i| placed[i].parent) {
                            Some(parent) if dirs.contains_key(&parent) => cur = parent,
                            _ => break,
                        }
                    }
                    1 => {
                        let from = walk.iter().position(|&d| d == cur).expect("on walk");
                        let loser = walk[from..]
                            .iter()
                            .map(|d| dirs[d])
                            .max_by_key(|&i| (moved_at(i), placed[i].ino))
                            .expect("cycle is not empty");
                        losers.push(loser);
                        break;
                    }
                    _ => break,
                }
            }
            for d in walk {
                state.insert(d, 2);
            }
        }
        if losers.is_empty() {
            return;
        }
        let wall = losers
            .iter()
            .filter_map(|&i| moved_at(i))
            .map(|h| h.wall)
            .max()
            .unwrap_or(0);
        let lost_found = lost_found_ino();
        for i in losers {
            placed[i].parent = lost_found;
        }
        // Lowest stamp, so a user's own `lost+found` directory wins the name
        // and this one merges into it.
        let version = Version {
            hlc: Hlc::default(),
            base: None,
            size: 0,
            mode: 0o755,
            mtime: wall,
            xattrs: BTreeMap::new(),
            content: Content::Inline(Vec::new()),
        };
        placed.push(Placed {
            ino: lost_found,
            kind: FileKind::Dir,
            parent: ROOT_INO,
            name: LOST_FOUND.to_string(),
            slot: Hlc::ZERO,
            version: Cow::Owned(version),
            seed: None,
            base: None,
            conflict: false,
        });
    }

    /// What a rebuild shows: live objects, and the removed directories
    /// they sit in. Deleted objects, which can far outnumber the live ones until they are
    /// purged, are read one at a time and not kept.
    fn sources(&self, t: &Tables<'_>) -> FsResult<BTreeMap<Ino, Source>> {
        let mut sources: BTreeMap<Ino, Source> = BTreeMap::new();
        let mut read = 0u64;
        for row in t.objects.iter().map_err(db)? {
            let (k, v) = row.map_err(db)?;
            let o: Object = dec(v.value())?;
            read += 1;
            if let Some(kind) = o.kind
                && o.alive()
            {
                sources.insert(k.value(), Source::new(kind, o));
            }
        }
        self.tree_reads.fetch_add(read, Ordering::Relaxed);

        // A write into a deleted directory recreates the path, for every name.
        let live: Vec<Ino> = sources.keys().copied().collect();
        for start in live {
            let parents: Vec<Ino> = sources[&start].places.iter().map(|(_, l)| l.1).collect();
            for mut parent in parents {
                for _ in 0..4096 {
                    if parent == ROOT_INO {
                        break;
                    }
                    if let Slot::Vacant(slot) = sources.entry(parent) {
                        let o = t.object(parent)?;
                        if o.kind != Some(FileKind::Dir) || o.home().is_none() {
                            break;
                        }
                        slot.insert(Source::new(FileKind::Dir, o));
                    }
                    let p = &sources[&parent];
                    let Some((_, up)) = p.home.filter(|_| p.kind == FileKind::Dir) else {
                        break;
                    };
                    parent = up;
                }
            }
        }
        Ok(sources)
    }

    /// Rebuild the visible tree from the registers.
    pub(super) fn reconcile(&self, t: &mut Tables<'_>) -> FsResult<()> {
        let sources = self.sources(t)?;

        let mut placed: Vec<Placed> = Vec::new();
        for (ino, o) in &sources {
            let (kind, Some(v)) = (o.kind, &o.version) else {
                continue;
            };
            if o.places.is_empty() {
                continue;
            }
            for (slot, (_, parent, name)) in &o.places {
                placed.push(Placed {
                    ino: *ino,
                    kind,
                    parent: *parent,
                    name: name.clone(),
                    slot: *slot,
                    version: Cow::Borrowed(v),
                    seed: None,
                    base: None,
                    conflict: false,
                });
            }
            if kind == FileKind::Dir {
                continue;
            }
            // Versions written concurrently with the winner survive as copies,
            // next to the object's first name.
            let (_, (_, primary_parent, primary_name)) = &o.places[0];
            for loser in &o.losers {
                let cino = conflict_ino(*ino, loser.hlc);
                // The copy's own register, read here: a resolved one is a deleted object.
                let s = t.object(cino)?;
                if s.unlinked() {
                    continue; // the user resolved it
                }
                let (parent, name) = s.home().map_or(
                    (*primary_parent, conflict_name(primary_name, loser.hlc)),
                    |(_, l)| (l.1, l.2.clone()),
                );
                placed.push(Placed {
                    ino: cino,
                    kind,
                    parent,
                    name,
                    slot: Hlc::ZERO,
                    version: s
                        .winner()
                        .map_or(Cow::Borrowed(loser), |v| Cow::Owned(v.clone())),
                    seed: Some(loser.hlc),
                    base: Some((*primary_parent, primary_name.clone())),
                    conflict: true,
                });
            }
        }

        Self::break_cycles(&sources, &mut placed);

        let mut by_parent: HashMap<Ino, Vec<usize>> = HashMap::new();
        for (idx, p) in placed.iter().enumerate() {
            by_parent.entry(p.parent).or_default().push(idx);
        }

        let mut want = Shown::default();
        let mut queue = VecDeque::from([ROOT_INO]);
        let mut paths: HashMap<Ino, String> = HashMap::from([(ROOT_INO, String::new())]);
        // Directories that lost a name collision to another directory: their
        // children appear in the winner.
        let mut merged: HashMap<Ino, Vec<Ino>> = HashMap::new();
        // Names shown per file, for its link count.
        let mut links: HashMap<Ino, u32> = HashMap::new();
        // Conflict records by file; a hardlinked file can lose several collisions.
        let mut recs: HashMap<Ino, Vec<ConflictRec>> = HashMap::new();
        // The other names that a shown entry stands for, by index in `placed`.
        let mut also: HashMap<usize, Vec<(Ino, Hlc)>> = HashMap::new();
        while let Some(dir) = queue.pop_front() {
            let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
            let from = std::iter::once(dir).chain(merged.get(&dir).cloned().unwrap_or_default());
            for source in from {
                for &idx in by_parent.get(&source).into_iter().flatten() {
                    groups
                        .entry(placed[idx].name.as_str())
                        .or_default()
                        .push(idx);
                }
            }
            // (index, name to show, whether it is shown as a conflict, name it collided on)
            let mut shown: Vec<(usize, String, bool, &str)> = Vec::new();
            for (name, mut group) in groups {
                group.sort_by_key(|&i| std::cmp::Reverse(placed[i].version.hlc));
                // Two names of one object under one string are one entry that
                // stands for both.
                let mut first: HashMap<Ino, usize> = HashMap::new();
                group.retain(|&i| match first.get(&placed[i].ino) {
                    Some(&kept) => {
                        also.entry(kept)
                            .or_default()
                            .push((placed[i].ino, placed[i].slot));
                        false
                    }
                    None => {
                        first.insert(placed[i].ino, i);
                        true
                    }
                });
                let winner = group[0];
                // A copy named earlier may have taken this very string: it gives way.
                if let Some(pos) = shown.iter().position(|(_, n, _, _)| n == name) {
                    let mut renamed = format!("{name} 2");
                    while shown.iter().any(|(_, n, _, _)| *n == renamed) {
                        renamed.push_str(" 2");
                    }
                    shown[pos].1 = renamed;
                }
                shown.push((winner, name.to_string(), placed[winner].conflict, name));
                for &loser in &group[1..] {
                    if placed[winner].kind == FileKind::Dir && placed[loser].kind == FileKind::Dir {
                        merged
                            .entry(placed[winner].ino)
                            .or_default()
                            .push(placed[loser].ino);
                        also.entry(winner)
                            .or_default()
                            .push((placed[loser].ino, placed[loser].slot));
                        continue;
                    }
                    let mut copy = conflict_name(name, placed[loser].version.hlc);
                    while shown.iter().any(|(_, n, _, _)| *n == copy) {
                        copy.push_str(" 2");
                    }
                    shown.push((loser, copy, true, name));
                }
            }
            for (idx, name, conflict, collided) in shown {
                let p = &placed[idx];
                let v = &p.version;
                let inode = Inode {
                    kind: p.kind,
                    mode: v.mode,
                    nlink: if p.kind == FileKind::Dir { 2 } else { 1 },
                    size: v.size,
                    mtime: v.mtime,
                    ctime: v.mtime,
                    parent: dir,
                    content: v.content.clone(),
                    xattrs: v.xattrs.clone(),
                };
                want.inodes.insert(p.ino, encode(&inode));
                want.dirents.insert((dir, name.clone()), p.ino);
                let slots: Vec<(Ino, Hlc)> = std::iter::once((p.ino, p.slot))
                    .chain(also.get(&idx).into_iter().flatten().copied())
                    .collect();
                want.names.insert((dir, name.clone()), enc(&slots));
                if p.kind != FileKind::Dir {
                    *links.entry(p.ino).or_insert(0u32) += 1;
                }
                let path = format!("{}/{name}", paths[&dir]);
                if conflict {
                    let rec = ConflictRec {
                        path: path.clone(),
                        entry: (dir, name.clone()),
                        base: p.base.clone().unwrap_or((dir, collided.to_string())),
                        seed: p.seed,
                    };
                    recs.entry(p.ino).or_default().push(rec);
                }
                if p.kind == FileKind::Dir {
                    paths.insert(p.ino, path);
                    queue.push_back(p.ino);
                }
            }
        }
        for (ino, recs) in recs {
            want.conflicts.insert(ino, enc(&recs));
        }
        for (ino, n) in links.into_iter().filter(|&(_, n)| n > 1) {
            let mut inode = decode(&want.inodes[&ino])?;
            inode.nlink = n;
            want.inodes.insert(ino, encode(&inode));
        }
        let unreached = placed
            .iter()
            .filter(|p| !want.inodes.contains_key(&p.ino))
            .count();
        // Writing needs only `want`.
        drop(placed);
        drop(sources);
        want.write(t)?;
        if unreached > 0 {
            t.counters.insert(UNREACHED, unreached as u64).map_err(db)?;
        } else {
            t.counters.remove(UNREACHED).map_err(db)?;
        }
        t.counters.remove(STALE).map_err(db)?;
        Ok(())
    }
}
