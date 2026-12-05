//! The status report: this node's view of the filesystem and its health.

use super::Daemon;
use crate::control::{
    GcStatus, LogStatus, MemberStatus, NodeReport, NodeState, NodeStats, Repair, Shortfall,
    Staging, Status, Stranded, TickBusy, Tier, Usage, Verdict,
};
use crate::error::Error;
use crate::load::Load;
use crate::members::{Member, Membership};
use crate::net::NodeId;
use crate::ops::FsOps;
use crate::protocol::{Health, Message};
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::standing::{Judged, Liveness, NANOS_PER_SEC};

/// Is the data safe right now? Copies beyond what the storage nodes allow are
/// not expected, so a file is only a worry if it has fewer than it could have.
/// A lost member's copies no longer count and have been re-made elsewhere, so
/// once nothing is short and no repair runs it no longer reduces redundancy;
/// a merely down member may still return, so it does.
fn verdict_of(
    wanted: u32,
    possible: u32,
    unreplicated: &[Shortfall],
    repair: Option<&Repair>,
    members: &[MemberStatus],
    stranded: &[Stranded],
) -> Verdict {
    let target = wanted.min(possible);
    let behind = || unreplicated.iter().filter(|f| f.copies < target);
    // A single copy that only an unreachable member is known to hold.
    let stuck = target > 1 && !stranded.is_empty();
    if stuck || behind().any(|f| f.tier() == Tier::AtRisk) || repair.is_some_and(|r| r.at_risk > 0)
    {
        Verdict::AtRisk
    } else if behind().next().is_some()
        || repair.is_some()
        || members.iter().any(|m| m.state == NodeState::Down)
    {
        Verdict::Degraded
    } else if possible < wanted {
        Verdict::BestEffort
    } else {
        Verdict::Safe
    }
}

/// Fold a member's report into the cluster view: each member counts only its
/// own share of the chunks, so the counts and the repair work add up.
fn merge_health(into: &mut Health, from: &Health) {
    for f in &from.unreplicated {
        match into.unreplicated.iter_mut().find(|g| g.copies == f.copies) {
            Some(g) => g.chunks += f.chunks,
            None => into.unreplicated.push(*f),
        }
    }
    into.unreplicated.sort_by_key(|f| f.copies);
    if let Some(r) = from.repair {
        let mine = into.repair.get_or_insert(Repair {
            at_risk: 0,
            degraded: 0,
        });
        mine.at_risk += r.at_risk;
        mine.degraded += r.degraded;
    }
}

/// Roughly how much data fits: the space members offer, divided by N.
pub(super) fn usable_bytes(membership: &Membership) -> u64 {
    let offered: u64 = membership.members().iter().map(|m| m.offer_bytes).sum();
    membership
        .filesystem()
        .map_or(0, |f| offered / u64::from(f.copies.max(1)))
}

impl Daemon {
    /// This node's own replication state: what it gossips and contributes to `status`.
    pub(super) fn local_health(&self) -> Health {
        let (unreplicated, repair) = self
            .with_view(|v| {
                (
                    self.replicator.unreplicated(v),
                    self.replicator.repair_progress(v),
                )
            })
            .unwrap_or_default();
        self.health_with(unreplicated, repair)
    }

    /// [`Self::local_health`] for a hello, which does not wait for a replication round that
    /// holds the state: `None` then, and peers keep what they were last told.
    pub(super) fn local_health_if_free(&self) -> Option<Health> {
        let (unreplicated, repair) = self
            .with_view(|v| self.replicator.report_if_free(v))
            .unwrap_or(Some(Default::default()))?;
        Some(self.health_with(unreplicated, repair))
    }

    fn health_with(&self, unreplicated: Vec<Shortfall>, repair: Option<Repair>) -> Health {
        let now = self.clock.now();
        let (members, me) = {
            let m = self.membership.lock().unwrap();
            (m.members(), m.me())
        };
        let seen = self.liveness.sightings(&members, me, now);
        let reports = self.liveness.reports_for_absent(&members, me, now);
        let slept = self.liveness.slept_sightings(now);
        Health {
            load: self.local_load(),
            seen,
            reports,
            slept,
            unreplicated,
            repair,
        }
    }

    /// How far behind this node's tick and inbox are, as it gossips it.
    pub(super) fn local_load(&self) -> Load {
        let began = self
            .last_tick
            .lock()
            .unwrap()
            .unwrap_or(self.liveness.started());
        let inbox = self.transport().and_then(|t| t.inbox());
        Load {
            tick_secs_ago: self.clock.now().saturating_sub(began) / NANOS_PER_SEC,
            inbox_messages: inbox.map_or(0, |i| i.messages),
            inbox_bytes: inbox.map_or(0, |i| i.bytes),
        }
    }

    /// Remember whether the member at `from` is behind, going by what it just
    /// gossiped; `View::behind` follows.
    pub(super) fn note_load(&self, from: NodeId, load: Load) {
        let Some(member) = self
            .membership
            .lock()
            .unwrap()
            .members()
            .iter()
            .find(|m| m.endpoint == from)
            .map(|m| m.id)
        else {
            return;
        };
        let mut behind = self.behind.lock().unwrap();
        let was = behind.contains(&member);
        if load.is_behind(self.config.behind_inbox_messages, was) {
            behind.insert(member);
        } else {
            behind.remove(&member);
        }
    }

    /// This node's storage figures: what it answers peers that ask.
    pub(super) fn local_node_stats(&self) -> Result<NodeStats, Error> {
        let stats = self.fs.stats()?;
        // Not held over the survey below: hellos wait for the member list.
        let offer_bytes = self
            .membership
            .lock()
            .unwrap()
            .my_offer(self.config.offer_bytes);
        Ok(NodeStats {
            usage: Usage {
                chunks: stats.chunks,
                stored_bytes: stats.stored_bytes,
                offer_bytes,
            },
            efficiency: self.fs.efficiency()?,
            pending_gc_bytes: self.gc.lock().unwrap().last.pending_bytes,
        })
    }

    /// Ask every member that is up for its storage figures, and wait for the
    /// answers together. A member that does not answer is listed without any.
    pub(super) fn node_reports(&self) -> Result<Vec<NodeReport>, Error> {
        let now = self.clock.now();
        let (members, me) = {
            let m = self.membership.lock().unwrap();
            (m.members(), m.me())
        };
        let up = |m: &Member| self.liveness.is_up(m.endpoint, now);
        let asked: Vec<NodeId> = members
            .iter()
            .filter(|m| Some(m.id) != me && up(m))
            .map(|m| m.endpoint)
            .collect();
        self.stats_replies.lock().unwrap().clear();
        if let Some(transport) = self.transport() {
            for peer in &asked {
                transport.send(*peer, Message::StatsRequest.encode());
            }
        }
        self.wait_for(|| {
            let got = self.stats_replies.lock().unwrap();
            asked.iter().all(|p| got.contains_key(p)).then_some(())
        });
        let mut replies = std::mem::take(&mut *self.stats_replies.lock().unwrap());
        let mut rows = Vec::new();
        for m in members {
            let is_self = Some(m.id) == me;
            rows.push(NodeReport {
                member: m.id,
                addr: m.addr.clone(),
                is_self,
                stats: if is_self {
                    Some(self.local_node_stats()?)
                } else {
                    replies.remove(&m.endpoint)
                },
            });
        }
        Ok(rows)
    }

    pub(super) fn status(&self) -> Result<Status, Error> {
        self.status_with_gate().map(|(status, _)| status)
    }

    /// The status, and whether the data is safe enough for the next member of a rolling
    /// upgrade to restart: the verdict is as it is but for members that are down.
    pub(super) fn status_with_gate(&self) -> Result<(Status, bool), Error> {
        let stats = self.fs.stats()?;
        let mut health = self.local_health();
        let held_since = self.gc.lock().unwrap().last.held_since;
        let gc_waiting_on = held_since.map_or_else(Vec::new, |since| self.gc_waiting_on(since));
        let lost = self.with_view(|v| v.lost.clone()).unwrap_or_default();
        // Both look at the member list: ask before `status` holds it.
        let paused = self.paused_members(self.clock.now());
        let upgrade = self.upgrade_status(self.clock.now());
        let rechecking = self
            .with_view(|v| self.replicator.rechecking(v))
            .unwrap_or(0);
        // What reads all metadata, or waits for a replication round, comes before the member
        // list is taken: hellos wait for that, and a node that sends none looks down.
        // A failed survey should not hide the rest of the report.
        let efficiency = self.fs.efficiency().unwrap_or_default();
        let log = LogStatus {
            entries: self.fs.log_len().unwrap_or(0),
            objects: self.fs.object_count().unwrap_or(0),
        };
        let conflicts = self.fs.conflicts()?;
        let staging = {
            let s = self.fs.staging_stats()?;
            Staging {
                chunks: s.chunks,
                bytes: s.stored_bytes,
                waiting_on: if s.chunks > 0 {
                    self.replicator.staged_waiting_on()
                } else {
                    None
                },
            }
        };
        let full = self.replicator.full_members();
        let membership = self.membership.lock().unwrap();
        let filesystem = membership.filesystem().cloned();
        let now = self.clock.now();
        let behind_now = self.behind.lock().unwrap().clone();
        let transport = self.transport();
        let standin_days = filesystem.as_ref().map_or(0, |f| f.standin_days);
        let mut unheard = Vec::new();
        let mut stranded = Vec::new();
        let members: Vec<MemberStatus> = membership
            .members()
            .into_iter()
            .map(|m| {
                let is_self = membership.me() == Some(m.id);
                let (state, up) = if is_self {
                    (Liveness::own_state(&m), true)
                } else {
                    self.liveness.peer_standing(
                        &m,
                        Judged {
                            lost: &lost,
                            paused: &paused,
                        },
                        now,
                    )
                };
                // A member in its upgrade pause is back soon: what it last reported
                // still counts and nothing about it is alarming.
                let expected = up || paused.contains(&m.id);
                let (release, protocol, upgrade) = self.member_upgrade(m.endpoint, is_self);
                if !is_self {
                    // Only a member that is up speaks for its own chunks.
                    let merged = expected
                        && self
                            .liveness
                            .with_health(m.endpoint, |h| merge_health(&mut health, h))
                            .is_some();
                    if !merged {
                        unheard.push(m.id);
                    }
                    if !expected
                        && let Some(r) = self.liveness.last_report(&m, now)
                        && r.chunks > 0
                    {
                        stranded.push(r);
                    }
                }
                let last_seen = (!up).then(|| self.liveness.last_seen(&m, now));
                MemberStatus {
                    id: m.id,
                    addr: m.addr,
                    state,
                    release,
                    protocol,
                    upgrade,
                    offer_bytes: m.offer_bytes,
                    weight_bytes: m.weight_bytes,
                    site: m.site,
                    storage_only: m.storage_only,
                    is_self,
                    behind: if !up {
                        None
                    } else if is_self {
                        Some(self.local_load())
                    } else {
                        self.liveness.load_of(m.endpoint)
                    }
                    .filter(|l| {
                        // A peer is behind by the same verdict the replicator acts on
                        // (with its hysteresis); this node has no gossiped verdict.
                        if is_self {
                            l.is_behind(self.config.behind_inbox_messages, false)
                        } else {
                            behind_now.contains(&m.id)
                        }
                    }),
                    standin_secs_left: self.liveness.standin_secs_left(m.id, standin_days, now),
                    last_seen,
                    rtt_micros: (up && !is_self)
                        .then(|| {
                            transport
                                .as_ref()
                                .and_then(|t| t.rtt(m.endpoint))
                                .map(|d| d.as_micros() as u64)
                                .or_else(|| {
                                    let nanos =
                                        self.latency.lock().unwrap().estimate(m.endpoint, now);
                                    nanos.map(|n| n / 1_000)
                                })
                        })
                        .flatten(),
                    problem: if up {
                        None
                    } else {
                        transport.as_ref().and_then(|t| t.last_error(m.endpoint))
                    },
                }
            })
            .collect();
        let Health {
            unreplicated,
            repair,
            seen: _,
            reports: _,
            slept: _,
            load: _,
        } = health;
        let nodes = members.len() as u32;
        // Only members offering space, and with room left, can hold a copy.
        let storage_nodes = membership
            .members()
            .iter()
            .filter(|m| m.takes_copies() && !full.contains(&m.id))
            .count() as u32;
        let copies_possible = filesystem
            .as_ref()
            .map_or(0, |f| f.copies.min(storage_nodes));
        let usable_bytes = usable_bytes(&membership);
        let mut warnings = Vec::new();
        for m in &members {
            if full.contains(&m.id) {
                warnings.push(format!(
                    "{} is full: it cannot take new copies{}",
                    m.addr,
                    if m.is_self { " (this node)" } else { "" }
                ));
            }
        }
        for m in &members {
            if let Some(load) = &m.behind {
                warnings.push(format!(
                    "{} is {}{}",
                    m.addr,
                    load.behind_text(),
                    if m.is_self {
                        " (this node)"
                    } else {
                        "; it is sent nothing new until it catches up"
                    }
                ));
            }
        }
        if let Some(f) = &filesystem
            && copies_possible < f.copies
        {
            warnings.push(format!(
                "redundancy: {} wanted, {} possible (only {} node{} can store copies)",
                f.copies,
                copies_possible,
                storage_nodes,
                if storage_nodes == 1 { "" } else { "s" }
            ));
        }
        if let Some(f) = &filesystem {
            // A site is a label, or the member itself when it has none.
            let site = |m: &crate::members::Member| {
                if m.site.is_empty() {
                    format!("#{}", m.id)
                } else {
                    format!("={}", m.site)
                }
            };
            let all = membership.members();
            // A site only counts if some member there offers space; a full or lost one still does.
            let offering = |m: &&crate::members::Member| m.takes_copies();
            let declared: std::collections::HashSet<String> =
                all.iter().filter(offering).map(&site).collect();
            let reachable: std::collections::HashSet<String> = all
                .iter()
                .filter(|m| m.takes_copies() && !full.contains(&m.id) && !lost.contains(&m.id))
                .map(&site)
                .collect();
            let wanted = (f.copies as usize).min(declared.len());
            if all.iter().filter(offering).any(|m| !m.site.is_empty()) && reachable.len() < wanted {
                warnings.push(format!(
                    "sites: copies should span {wanted} sites, but only {} can take them \
                     (a site is full, lost or offers nothing)",
                    reachable.len()
                ));
            }
        }
        let verdict = filesystem.as_ref().map(|f| {
            verdict_of(
                f.most_copies(),
                f.most_copies().min(storage_nodes),
                &unreplicated,
                repair.as_ref(),
                &members,
                &stranded,
            )
        });
        // A restart takes a member away for a while and loses nothing, so only a chunk down
        // to its last copy holds it back: one short of a copy elsewhere (a laptop asleep
        // with no room for stand-ins) does not. Members that are gone are left out, and one
        // that is only briefly unseen may be back at once, so it still counts.
        let gone = |m: &MemberStatus| {
            m.state == NodeState::Down
                && m.last_seen
                    .is_some_and(|l| l.secs_ago >= super::STANDIN_AFTER.as_secs())
        };
        let present: Vec<MemberStatus> = members.iter().filter(|m| !gone(m)).cloned().collect();
        let gate = filesystem.as_ref().is_some_and(|f| {
            matches!(
                verdict_of(
                    f.most_copies(),
                    f.most_copies().min(storage_nodes),
                    &unreplicated,
                    repair.as_ref(),
                    &present,
                    &stranded,
                ),
                Verdict::Safe | Verdict::BestEffort | Verdict::Degraded
            )
        });
        Ok((
            Status {
                stopping: self.stopping.load(Ordering::SeqCst),
                verdict,
                filesystem,
                node_state: NodeState::Online,
                efficiency,
                usage: Usage {
                    chunks: stats.chunks,
                    stored_bytes: stats.stored_bytes,
                    offer_bytes: membership.my_offer(self.config.offer_bytes),
                },
                staging,
                cache: self.fs.cache_stats(),
                kept_local: self.fs.kept_paths(),
                members,
                upgrade,
                nodes,
                copies_possible,
                usable_bytes,
                unreplicated,
                repair,
                rechecking,
                unheard,
                stranded,
                log,
                scrub: self.scrubber.status(
                    now,
                    Duration::from_secs(self.config.scrub_period_secs),
                    self.on_battery(),
                    self.replicator.healing(),
                ),
                gc: {
                    let gc = self.gc.lock().unwrap();
                    GcStatus {
                        pending_chunks: gc.last.pending_chunks,
                        pending_bytes: gc.last.pending_bytes,
                        reclaimed_chunks: gc.reclaimed_chunks,
                        reclaimed_bytes: gc.reclaimed_bytes,
                        waiting_on: gc_waiting_on,
                        purging: self.purging.lock().unwrap().is_some(),
                    }
                },
                warnings,
                conflicts,
                tick_busy: self.tick_busy().filter(|(busy, _)| *busy > 0.8).map(
                    |(busy, avg_ms)| TickBusy {
                        percent: (busy * 100.0).round() as u32,
                        avg_ms: avg_ms.round() as u64,
                    },
                ),
            },
            gate,
        ))
    }
}
