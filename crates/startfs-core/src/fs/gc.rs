//! Garbage collection of chunks no file references any more.
//!
//! Deleting or overwriting a file only changes metadata. A chunk that nothing
//! in the visible tree references is an orphan; it is removed once it has been
//! an orphan for the retention period. There is no reference counting: each
//! pass looks at what the tree references right now.
//!
//! A chunk a kept version uses (ADR 0008) is still an orphan, so its retention
//! runs alongside the window, but it is reclaimed only once no version needs it.
//!
//! An eligible orphan is only reclaimed once the reclaim gate opens for it:
//! the caller vouches that this member has caught up with every other member
//! since the orphan became eligible, so no re-reference can be pending.

use super::*;
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// A look at all metadata that costs less than this is taken whenever the tree has changed.
const CHEAP_LOOK: Duration = Duration::from_millis(10);

/// A costlier one may take one part in this many of the time.
const LOOK_SHARE: u32 = 20;

/// The chunks in use as [`LocalFs::refresh_used`] last found them. Only replication and what
/// it reports read this: nothing is removed on its word (collection reads the tree itself).
#[derive(Default)]
pub(super) struct Used {
    /// The tree generation looked at; `None` before the first look.
    generation: Option<u64>,
    chunks: HashSet<ChunkId>,
    /// The earliest the tree is looked at again.
    next: Nanos,
}

/// What a collection pass found and did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GcReport {
    pub reclaimed_chunks: u64,
    pub reclaimed_bytes: u64,
    /// Orphans still waiting out the retention period.
    pub pending_chunks: u64,
    pub pending_bytes: u64,
    /// When the latest orphan the reclaim gate is holding back became
    /// eligible; `None` if the gate held nothing back.
    pub held_since: Option<u64>,
}

impl LocalFs {
    /// Remove chunks (replicas and staged) that have been unreferenced for
    /// at least `retention`, as observed by this node, and for which
    /// `gate_open(eligible_at, purged)` holds. Orphans first seen at or before
    /// `purge_cutoff` need no retention at all (a purge, so `purged` is set for
    /// them); later ones still do.
    pub fn collect_garbage(
        &self,
        retention: Duration,
        purge_cutoff: Option<u64>,
        gate_open: impl Fn(u64, bool) -> bool,
    ) -> FsResult<GcReport> {
        let now = self.clock.now();
        let retention = retention.as_nanos() as u64;
        // Chunk files are removed only after the transaction below has committed durably, which
        // also persists the lazy commits before it: a delete that a crash would undo never
        // loses the chunks of the file it brings back.
        let mut doomed: Vec<ChunkId> = Vec::new();
        let report = self.run(true, |t| {
            let mut referenced = tree_chunks(&t.inodes)?;
            referenced.extend(self.pins.held());
            let versioned = t.version_chunks(now, self.window(), true)?;
            let only_versions = versioned
                .iter()
                .filter(|(id, _)| !referenced.contains(*id))
                .map(|(_, len)| len)
                .sum();
            self.version_bytes.store(only_versions, Ordering::SeqCst);
            let mut present: HashMap<ChunkId, u64> = HashMap::new();
            for (id, size, _) in self.chunks.list()?.into_iter().chain(self.staging.list()?) {
                *present.entry(id).or_default() += size;
            }
            let mut report = GcReport::default();
            let known: Vec<(Vec<u8>, u64)> = t
                .orphans
                .iter()
                .map_err(db)?
                .map(|r| r.map(|(k, v)| (k.value().to_vec(), v.value())))
                .collect::<Result<_, _>>()
                .map_err(db)?;
            let mut since: HashMap<Vec<u8>, u64> = known.into_iter().collect();
            for (key, _) in since.clone() {
                let id: Option<ChunkId> = key.as_slice().try_into().ok();
                if id.is_none_or(|id| referenced.contains(&id) || !present.contains_key(&id)) {
                    t.orphans.remove(key.as_slice()).map_err(db)?;
                    since.remove(&key);
                }
            }
            for (id, size) in present {
                if referenced.contains(&id) {
                    continue;
                }
                let first = *since.entry(id.to_vec()).or_insert(now);
                if versioned.contains_key(&id) {
                    // Held by a version, not waiting for GC: its retention runs meanwhile, but
                    // never more than one retention behind, so that once the version is released
                    // the gate still needs a catch-up from about then (a restore made elsewhere
                    // just before may be on its way).
                    let first = first.max(now.saturating_sub(retention));
                    t.orphans.insert(id.as_slice(), first).map_err(db)?;
                    continue;
                }
                let purged = purge_cutoff.is_some_and(|cutoff| first <= cutoff);
                let eligible_at = if purged {
                    first
                } else {
                    first.saturating_add(retention)
                };
                let held = now >= eligible_at && !gate_open(eligible_at, purged);
                if held {
                    report.held_since = report.held_since.max(Some(eligible_at));
                }
                if now >= eligible_at && !held {
                    doomed.push(id);
                    t.orphans.remove(id.as_slice()).map_err(db)?;
                    report.reclaimed_chunks += 1;
                    report.reclaimed_bytes += size;
                } else {
                    t.orphans.insert(id.as_slice(), first).map_err(db)?;
                    report.pending_chunks += 1;
                    report.pending_bytes += size;
                }
            }
            Ok(report)
        })?;
        self.remove_unused(&doomed, |id| {
            self.chunks.remove(id);
            self.staging.remove(id);
        })?;
        Ok(report)
    }

    /// Work out again which chunks a file or kept version uses, if the tree has
    /// changed since. It reads every register, so the replicator does it at most
    /// once a round, only when it has held chunks to look at, and where that is slow
    /// no more often than [`LOOK_SHARE`] allows. `None` when what is known now matches the
    /// tree; otherwise it is older, and this is when the next look is due. Directories with
    /// copies of their own decide what is handed off and dropped, so with them every change
    /// is looked at.
    pub fn refresh_used(&self) -> Option<Nanos> {
        let generation = self.tree_generation.load(Ordering::SeqCst);
        let looked = self.used.lock().unwrap().generation == Some(generation)
            && self.wants.lock().unwrap().generation == Some(generation);
        if looked {
            return None;
        }
        let begun = self.clock.now();
        if !self.has_dir_copies() {
            let used = self.used.lock().unwrap();
            if used.generation.is_some() && begun < used.next {
                return Some(used.next);
            }
        }
        let mut cost = Duration::ZERO;
        let (now, window) = (self.clock.now(), self.window());
        let (default, dirs) = {
            let policy = self.policy.lock().unwrap();
            (policy.default, policy.dirs.clone())
        };
        let looked = self.run(false, |t| {
            // Timed in here: waiting for the node lock is no cost of the look.
            let started = Instant::now();
            self.surveying();
            let mut used = tree_chunks(&t.inodes)?;
            used.extend(t.version_chunks(now, window, false)?.into_keys());
            let wants = self.work_out_wants(t, &dirs)?;
            cost = started.elapsed();
            Ok((used, wants))
        });
        match looked {
            Ok((chunks, wants)) => {
                let wait = if cost < CHEAP_LOOK {
                    Duration::ZERO
                } else {
                    cost * LOOK_SHARE
                };
                *self.used.lock().unwrap() = Used {
                    generation: Some(generation),
                    chunks,
                    next: begun.saturating_add(wait.as_nanos() as u64),
                };
                self.keep_wants(generation, wants, default);
                None
            }
            Err(e) => {
                eprintln!("startfs: cannot work out which chunks are in use: {e}");
                Some(begun)
            }
        }
    }

    /// Whether no file or kept version used the chunk when [`Self::refresh_used`] last
    /// looked, so it is garbage waiting to be reclaimed: repair does not copy it.
    /// Never, before the first look.
    pub fn is_unused(&self, id: &ChunkId) -> bool {
        let used = self.used.lock().unwrap();
        used.generation.is_some() && !used.chunks.contains(id)
    }

    /// Remove from staging those of `ids` that no file in the visible tree or kept version
    /// refers to, and return them. A write commit pins the chunks it stores until the
    /// transaction that makes a file refer to them has committed, and this reads the pins and the
    /// tree under the same lock, so a chunk that is about to be referenced is never taken for an orphan.
    pub fn drop_unreferenced(&self, ids: &[ChunkId]) -> FsResult<Vec<ChunkId>> {
        let orphans = self.run(true, |t| {
            self.surveying();
            let mut referenced = tree_chunks(&t.inodes)?;
            referenced.extend(self.pins.held());
            let mut orphans: Vec<ChunkId> = ids
                .iter()
                .filter(|id| !referenced.contains(*id) && self.has_staged(id))
                .copied()
                .collect();
            // A kept version's chunks are replicated like the tree's. Looked up only when
            // the tree leaves something out, since it reads every object's register.
            if !orphans.is_empty() {
                let versioned = t.version_chunks(self.clock.now(), self.window(), false)?;
                orphans.retain(|id| !versioned.contains_key(id));
            }
            Ok(orphans)
        })?;
        // The commit above is durable and persists the lazy ones before it, so a delete that
        // made these orphans cannot be undone by a crash once they are gone.
        self.remove_unused(&orphans, |id| self.staging.remove(id))?;
        Ok(orphans)
    }

    /// Run `hook` once, in the next removal of unused chunks, after it has looked at the tree
    /// and before it removes anything: the moment a concurrent write races it. For tests.
    pub fn before_next_removal(&self, hook: impl FnOnce() + Send + 'static) {
        self.pins.after_look(Box::new(hook));
    }

    /// Remove the chunk files of chunks found unreferenced by a transaction that has since
    /// committed, unless a write has taken hold of one meanwhile (see [`super::pins`]).
    fn remove_unused(&self, ids: &[ChunkId], remove: impl Fn(&ChunkId)) -> FsResult<()> {
        self.pins.remove_unused(
            ids,
            |unused| {
                self.view(|v| {
                    for id in tree_chunks(&v.inodes)? {
                        unused.remove(&id);
                    }
                    Ok(())
                })
            },
            remove,
        )
    }
}

/// The chunks the files in the visible tree refer to.
fn tree_chunks(inodes: &impl ReadableTable<u64, &'static [u8]>) -> FsResult<HashSet<ChunkId>> {
    let mut chunks = HashSet::new();
    for row in inodes.iter().map_err(db)? {
        if let Content::Chunks(refs) = decode(row.map_err(db)?.1.value())?.content {
            chunks.extend(refs.into_iter().map(|r| r.id));
        }
    }
    Ok(chunks)
}
