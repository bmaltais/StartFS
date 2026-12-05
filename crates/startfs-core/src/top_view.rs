//! `startfs top` as text: one screen built from the latest `activity` and `status` answers,
//! with short histories of the figures that move. Holds no clock and asks nothing: the
//! caller hands in each answer and the time it arrived.

use crate::activity::{ActivityReport, Categories, PeerActivity};
use crate::control::{NodeState, Status};
use crate::resources::Pressure;
use crate::status_view::{Names, headline, human, state_word};
use std::collections::VecDeque;
use std::time::Duration;

/// Samples kept per history; more than any bar drawn is wide.
const HISTORY: usize = 240;
/// The CPU figure is an average over this long: the 10 s `status` call would otherwise
/// show as a spike in whichever second it landed in.
const CPU_WINDOW: Duration = Duration::from_secs(10);

/// A daemon silent for this long, or three intervals if that is longer, is called slow.
const SLOW_AFTER: Duration = Duration::from_secs(3);

/// What `startfs top` knows. Every `now` is the time since it started.
pub struct Top {
    interval: Duration,
    activity: Option<ActivityReport>,
    status: Option<Status>,
    /// Why the last `activity` or `status` ask failed.
    activity_error: Option<String>,
    status_error: Option<String>,
    /// When `activity` last answered or failed, and when `status` last answered.
    heard_at: Duration,
    status_at: Duration,
    /// The daemon's CPU seconds at recent answers, and its share of a core across them.
    cpu_at: VecDeque<(Duration, f64)>,
    cpu_percent: Option<f64>,
    busy: VecDeque<f64>,
    queue: VecDeque<f64>,
    traffic: VecDeque<f64>,
}

impl Top {
    /// `interval`: how often the caller asks for `activity`.
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            activity: None,
            status: None,
            activity_error: None,
            status_error: None,
            heard_at: Duration::ZERO,
            status_at: Duration::ZERO,
            cpu_at: VecDeque::new(),
            cpu_percent: None,
            busy: VecDeque::new(),
            queue: VecDeque::new(),
            traffic: VecDeque::new(),
        }
    }

    pub fn activity(&mut self, now: Duration, answer: Result<ActivityReport, String>) {
        self.heard_at = now;
        let report = match answer {
            Ok(report) => report,
            Err(why) => {
                self.activity_error = Some(why);
                self.cpu_at.clear();
                self.cpu_percent = None;
                return;
            }
        };
        self.activity_error = None;
        let cpu = report.resources.cpu_secs;
        // A count that went down is a restarted daemon: start over.
        if cpu.is_none_or(|c| self.cpu_at.back().is_some_and(|(_, last)| c < *last)) {
            self.cpu_at.clear();
        }
        self.cpu_at.extend(cpu.map(|c| (now, c)));
        // Keep one sample at least CPU_WINDOW old, so the figure spans that long.
        while self.cpu_at.len() > 2 && now.saturating_sub(self.cpu_at[1].0) >= CPU_WINDOW {
            self.cpu_at.pop_front();
        }
        self.cpu_percent = match (self.cpu_at.front(), self.cpu_at.back()) {
            (Some((from, before)), Some((to, after))) if to > from => {
                Some((after - before) / (*to - *from).as_secs_f64() * 100.0)
            }
            _ => None,
        };
        let push = |history: &mut VecDeque<f64>, value| {
            history.push_back(value);
            if history.len() > HISTORY {
                history.pop_front();
            }
        };
        push(
            &mut self.busy,
            report
                .tick
                .as_ref()
                .map_or(0.0, |t| t.busy_fraction * 100.0),
        );
        push(&mut self.queue, report.queue.chunks as f64);
        let total: u64 = report
            .peers
            .iter()
            .filter_map(|p| p.traffic.as_ref())
            .map(|t| bytes(&t.sent) + bytes(&t.received))
            .sum();
        push(
            &mut self.traffic,
            total as f64 / report.window_secs.max(1.0),
        );
        self.activity = Some(report);
    }

    pub fn status(&mut self, now: Duration, answer: Result<Status, String>) {
        match answer {
            Ok(status) => {
                self.status = Some(status);
                self.status_at = now;
                self.status_error = None;
            }
            Err(why) => self.status_error = Some(why),
        }
    }

    /// The screen as plain lines, at most `rows` of them: members that do not fit are
    /// counted instead, so the figures below them stay in view. `cols` sizes the histories;
    /// clipping to the width is the caller's.
    pub fn render(&self, now: Duration, rows: usize, cols: usize) -> String {
        let mut head = vec![self.verdict_line(), self.freshness_line(now), String::new()];
        let mut members = self.member_lines();
        let tail = self.figure_lines(cols);
        // The header row, then as many members as leave room for the rest.
        let room = rows.saturating_sub(head.len() + tail.len() + 1);
        if members.len() > room + 1 {
            let kept = room.saturating_sub(1);
            let more = members.len() - 1 - kept;
            members.truncate(kept + 1);
            members.push(format!("  ... {more} more members"));
        }
        head.append(&mut members);
        head.extend(tail);
        head.truncate(rows);
        head.into_iter().map(|line| line + "\n").collect()
    }

    fn verdict_line(&self) -> String {
        if let Some(why) = &self.activity_error {
            return format!("cannot reach the daemon, retrying: {why}");
        }
        let Some(s) = &self.status else {
            return match &self.status_error {
                Some(why) => format!("no status, retrying: {why}"),
                None => "waiting for status...".to_string(),
            };
        };
        let Some(fs) = &s.filesystem else {
            return "no filesystem on this node".to_string();
        };
        let verdict = s
            .verdict
            .map_or_else(String::new, |v| headline(s, &Names::new(&s.members), v, fs));
        let stopping = if s.stopping { "stopping, " } else { "" };
        format!("{}: {stopping}{verdict}", fs.name)
    }

    fn freshness_line(&self, now: Duration) -> String {
        let silent = now.saturating_sub(self.heard_at);
        let first = if silent > SLOW_AFTER.max(self.interval * 3) {
            format!("daemon is slow: no answer for {} s", silent.as_secs())
        } else {
            format!("every {} s", self.interval.as_secs_f64())
        };
        let status = match (&self.status, &self.status_error) {
            (None, _) => "no status yet".to_string(),
            (Some(_), error) => format!(
                "status {} s old{}",
                now.saturating_sub(self.status_at).as_secs(),
                if error.is_some() { " (failing)" } else { "" }
            ),
        };
        format!("{first}, {status}, Ctrl-C to quit")
    }

    /// The members table, its header first. `status` names the members; the fresher
    /// `activity` gives each peer's state and figures.
    fn member_lines(&self) -> Vec<String> {
        let peers: &[PeerActivity] = self.activity.as_ref().map_or(&[], |a| &a.peers);
        let window = self
            .activity
            .as_ref()
            .map_or(1.0, |a| a.window_secs.max(1.0));
        let row = |name: &str, state: &str, peer: Option<&PeerActivity>| {
            let rate = |of: Option<&Categories>| {
                of.map_or_else(
                    || "-".to_string(),
                    |c| format!("{}/s", human((bytes(c) as f64 / window) as u64)),
                )
            };
            let traffic = peer.and_then(|p| p.traffic.as_ref());
            let in_flight = peer.map_or_else(|| "-".to_string(), |p| p.in_flight.to_string());
            format!(
                "{name:<26.26} {state:<9} {:>13} {:>13} {in_flight:>6}",
                rate(traffic.map(|t| &t.received)),
                rate(traffic.map(|t| &t.sent)),
            )
        };
        let mut out = vec![format!(
            "{:<26} {:<9} {:>13} {:>13} {:>6}",
            "MEMBER", "STATE", "IN (60 s)", "OUT (60 s)", "FLIGHT"
        )];
        match &self.status {
            Some(s) => {
                let names = Names::new(&s.members);
                for (m, name) in s.members.iter().zip(&names.short) {
                    let peer = peers.iter().find(|p| p.member == m.id);
                    let state = peer.map_or(m.state, |p| p.state);
                    let note = if m.is_self { " (this node)" } else { "" };
                    // Marked by the name: the row's end is full.
                    let name = format!("{name}{note}");
                    out.push(row(&name, state_word(state), peer));
                }
            }
            None => {
                for p in peers {
                    let state = match p.state {
                        NodeState::Online => "up",
                        other => state_word(other),
                    };
                    out.push(row(&p.addr, state, Some(p)));
                }
            }
        }
        out
    }

    /// Everything under the members table.
    fn figure_lines(&self, cols: usize) -> Vec<String> {
        let Some(a) = &self.activity else {
            return Vec::new();
        };
        let mut out = vec![String::new()];
        match &a.tick {
            Some(t) => {
                let p = &t.avg_phase_ms;
                out.push(format!(
                    "tick      busy {:.0}%, average {:.1} ms, longest {:.1} ms",
                    t.busy_fraction * 100.0,
                    t.avg_ms,
                    t.max_ms
                ));
                out.push(format!(
                    "  ms      flush {:.1}, sync {:.1}, receive {:.1}, gossip {:.1}, replicate {:.1}, other {:.1}",
                    p.flush, p.sync, p.receive, p.gossip, p.replicate, p.other
                ));
            }
            None => out.push(if a.enabled {
                "tick      no ticks in the window".to_string()
            } else {
                "tick      counters are off (`startfs config --activity on`)".to_string()
            }),
        }
        let oldest = a
            .queue
            .oldest_secs
            .map_or_else(String::new, |s| format!(", oldest waiting {s} s"));
        out.push(format!("queue     {} chunks{oldest}", a.queue.chunks));
        let r = &a.resources;
        let or_dash = |v: Option<String>| v.unwrap_or_else(|| "-".to_string());
        out.push(format!(
            "daemon    RSS {}, CPU {}",
            or_dash(r.rss_bytes.map(human)),
            or_dash(self.cpu_percent.map(|c| format!("{c:.1}%")))
        ));
        let psi = |p: Option<Pressure>| or_dash(p.map(|p| format!("{:.1}%", p.avg10)));
        out.push(format!(
            "pressure  memory {}, cpu {}, io {}; {} available",
            psi(r.memory_pressure),
            psi(r.cpu_pressure),
            psi(r.io_pressure),
            or_dash(r.mem_available_bytes.map(human))
        ));
        out.push(String::new());
        let width = cols.saturating_sub(32).min(HISTORY);
        let mut history = |label: &str, values: &VecDeque<f64>, full: Option<f64>, peak: String| {
            out.push(format!(
                "{label:<9} {:<width$} {peak}",
                bars(values, width, full)
            ));
        };
        let peak = |values: &VecDeque<f64>| {
            values
                .iter()
                .skip(values.len().saturating_sub(width))
                .fold(0.0, |a: f64, b| a.max(*b))
        };
        history(
            "busy",
            &self.busy,
            Some(100.0),
            format!("peak {:.0}%", peak(&self.busy)),
        );
        history(
            "queue",
            &self.queue,
            None,
            format!("peak {:.0}", peak(&self.queue)),
        );
        history(
            "traffic",
            &self.traffic,
            None,
            format!("peak {}/s", human(peak(&self.traffic) as u64)),
        );
        out
    }
}

fn bytes(c: &Categories) -> u64 {
    c.chunk.bytes + c.metadata.bytes + c.gossip.bytes + c.other.bytes
}

/// The last `width` values as block characters, scaled to `full`, or to the largest of them.
/// Anything above zero stands taller than zero.
fn bars(values: &VecDeque<f64>, width: usize, full: Option<f64>) -> String {
    const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let shown = values.iter().skip(values.len().saturating_sub(width));
    let full = full.unwrap_or_else(|| shown.clone().fold(0.0, |a: f64, b| a.max(*b)));
    shown
        .map(|v| {
            let level = if *v > 0.0 && full > 0.0 {
                ((v / full * 7.0).ceil() as usize).clamp(1, 7)
            } else {
                0
            };
            BLOCKS[level]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::{PeerTraffic, PhaseAvg, QueueActivity, TickActivity, Traffic};
    use crate::members::MemberId;
    use crate::resources::Resources;

    const SECOND: Duration = Duration::from_secs(1);

    fn report(peers: u32, queue: u64, cpu: f64) -> ActivityReport {
        let mut traffic = PeerTraffic::default();
        traffic.received.chunk = Traffic {
            bytes: 60 * 2048,
            messages: 1,
        };
        ActivityReport {
            enabled: true,
            window_secs: 60.0,
            peers: (0..peers)
                .map(|i| PeerActivity {
                    member: MemberId(i + 1),
                    addr: format!("node{i}.example.ts.net:7000"),
                    state: NodeState::Online,
                    in_flight: 3,
                    traffic: Some(traffic),
                })
                .collect(),
            tick: Some(TickActivity {
                ticks: 60,
                avg_ms: 4.0,
                max_ms: 90.0,
                avg_phase_ms: PhaseAvg::default(),
                busy_fraction: 0.25,
            }),
            queue: QueueActivity {
                chunks: queue,
                oldest_secs: Some(7),
            },
            chunk_sizes: Vec::new(),
            structures: Default::default(),
            resources: Resources {
                cpu_secs: Some(cpu),
                rss_bytes: Some(100 << 20),
                ..Default::default()
            },
        }
    }

    #[test]
    fn shows_figures_and_histories() {
        let mut top = Top::new(SECOND);
        top.activity(SECOND, Ok(report(1, 0, 10.0)));
        top.activity(SECOND * 2, Ok(report(1, 8, 10.5)));
        let text = top.render(SECOND * 2, 24, 80);
        for part in [
            "waiting for status",
            "2.0 KiB/s",
            "busy 25%, average 4.0 ms, longest 90.0 ms",
            "8 chunks, oldest waiting 7 s",
            "RSS 100.0 MiB, CPU 50.0%",
            "memory -",
            "▁█",
            "peak 8",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(text.lines().all(|l| l.chars().count() <= 80), "{text}");
    }

    #[test]
    fn a_costly_second_is_averaged_over_the_cpu_window() {
        let mut top = Top::new(SECOND);
        for second in 0..=20 {
            // Idle but for 0.45 s of work in the last second.
            let cpu = if second == 20 { 10.45 } else { 10.0 };
            top.activity(SECOND * second, Ok(report(1, 0, cpu)));
        }
        let text = top.render(SECOND * 20, 24, 80);
        assert!(text.contains("CPU 4.5%"), "{text}");
    }

    #[test]
    fn many_members_leave_the_figures_on_screen() {
        let mut top = Top::new(SECOND);
        top.activity(SECOND, Ok(report(30, 1, 1.0)));
        let text = top.render(SECOND, 24, 80);
        assert_eq!(text.lines().count(), 24, "{text}");
        assert!(text.contains("more members"), "{text}");
        assert!(text.lines().last().unwrap().starts_with("traffic"));
        assert_eq!(top.render(SECOND, 5, 80).lines().count(), 5);
    }

    #[test]
    fn says_when_the_daemon_is_slow_or_gone_and_recovers() {
        let mut top = Top::new(SECOND);
        top.activity(SECOND, Ok(report(1, 0, 10.0)));
        assert!(top.render(SECOND * 9, 24, 80).contains("no answer for 8 s"));
        top.activity(SECOND * 9, Err("connection refused".into()));
        let text = top.render(SECOND * 9, 24, 80);
        assert!(text.starts_with("cannot reach the daemon, retrying: connection refused"));
        // A restarted daemon's CPU count starts again: no figure until there are two.
        top.activity(SECOND * 10, Ok(report(1, 0, 0.1)));
        let text = top.render(SECOND * 10, 24, 80);
        assert!(!text.contains("cannot reach"), "{text}");
        assert!(text.contains("CPU -"), "{text}");
    }
}
