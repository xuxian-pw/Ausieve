//! Diagnostics of the running engine: the dropout count for the log, and the detailed
//! per-second statistics (`AUSIEVE_STATS=1`).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::output::OutputStats;
use crate::wasapi;

/// Counts the times the jitter buffer ran dry *while sound was playing*. It also runs dry
/// at the end of every sound (process loopback delivers nothing while nothing plays);
/// those are told apart by how long the next packet takes to arrive.
pub struct Dropouts {
    seen_underruns: u64,
    last_packet: Option<Instant>,
    count: u64,
    since: Instant,
}

impl Dropouts {
    /// Packets further apart than this are separate sounds.
    const IDLE: Duration = Duration::from_millis(200);
    const REPORT_EVERY: Duration = Duration::from_secs(60);

    pub fn new(now: Instant) -> Dropouts {
        Dropouts { seen_underruns: 0, last_packet: None, count: 0, since: now }
    }

    /// Packets arrived; `underruns` is the output's running total.
    pub fn packets(&mut self, now: Instant, underruns: u64) {
        if self.last_packet.is_some_and(|t| now - t < Self::IDLE) {
            self.count += underruns - self.seen_underruns;
        }
        self.seen_underruns = underruns;
        self.last_packet = Some(now);
    }

    /// The capture stream was reopened: the gap this causes is not a dropout.
    pub fn restarted(&mut self) {
        self.last_packet = None;
    }

    /// Once a minute: the dropouts in that minute, if there were any.
    pub fn report(&mut self, now: Instant) -> Option<u64> {
        if now - self.since < Self::REPORT_EVERY {
            return None;
        }
        self.since = now;
        Some(std::mem::take(&mut self.count)).filter(|&n| n > 0)
    }
}

/// Optional per-second diagnostics on stderr (`AUSIEVE_STATS=1`).
pub struct Stats {
    on: bool,
    rate: u32,
    since: Instant,
    packets: usize,
    min_pkt: usize,
    max_pkt: usize,
    last_pkt_at: Option<Instant>,
    max_gap: Duration,
    discontinuities: usize,
    max_cap_delay_100ns: u64,
    min_queue: usize,
    max_queue: usize,
    prev: OutputStats,
    /// Lines go to a printer thread: writing to a (piped) stderr from the capture
    /// thread can block it long enough to cause underruns.
    printer: Option<mpsc::Sender<String>>,
    last_qpc: Option<u64>,
    prev_arrival: Option<Instant>,
    seen_underruns: u64,
}

impl Stats {
    pub fn new(rate: u32, on: bool) -> Stats {
        let mut s = Stats {
            on,
            rate,
            since: Instant::now(),
            packets: 0,
            min_pkt: 0,
            max_pkt: 0,
            last_pkt_at: None,
            max_gap: Duration::ZERO,
            discontinuities: 0,
            max_cap_delay_100ns: 0,
            min_queue: 0,
            max_queue: 0,
            prev: OutputStats::default(),
            printer: None,
            last_qpc: None,
            prev_arrival: None,
            seen_underruns: 0,
        };
        if on {
            let (tx, rx) = mpsc::channel::<String>();
            std::thread::spawn(move || {
                for l in rx {
                    eprintln!("{l}");
                }
            });
            s.printer = Some(tx);
        }
        s.reset();
        s
    }

    fn reset(&mut self) {
        self.since = Instant::now();
        self.packets = 0;
        self.min_pkt = usize::MAX;
        self.max_pkt = 0;
        self.max_gap = Duration::ZERO;
        self.discontinuities = 0;
        self.max_cap_delay_100ns = 0;
        self.min_queue = usize::MAX;
        self.max_queue = 0;
    }

    pub fn packet(&mut self, frames: usize, qpc: u64, flags: u32) {
        if !self.on {
            return;
        }
        self.packets += 1;
        self.min_pkt = self.min_pkt.min(frames);
        self.max_pkt = self.max_pkt.max(frames);
        let now = Instant::now();
        if let Some(t) = self.last_pkt_at {
            self.max_gap = self.max_gap.max(now - t);
        }
        self.last_pkt_at = Some(now);
        if flags & wasapi::BUFFERFLAGS_DISCONTINUITY != 0 {
            self.discontinuities += 1;
        }
        self.max_cap_delay_100ns = self.max_cap_delay_100ns.max(wasapi::qpc_now_100ns().saturating_sub(qpc));
        // Individual events, with absolute QPC times (ms) for correlating with recordings:
        // a timestamp step larger than the previous packet means audio the engine never
        // delivered (lost), a large arrival gap with a normal step means late delivery.
        let gap_ms = self.last_pkt_gap_ms(now);
        if let Some(prev) = self.last_qpc {
            let step_ms = (qpc as f64 - prev as f64) / 10_000.0;
            let pkt_ms = frames as f64 * 1000.0 / self.rate as f64;
            if step_ms > pkt_ms + 0.5 || gap_ms > 13.0 {
                self.send(format!("event: packet at qpc {:.1} ms, arrival gap {gap_ms:.1} ms, timestamp step {step_ms:.1} ms ({:.1} ms of audio missing)", qpc as f64 / 10_000.0, (step_ms - pkt_ms).max(0.0)));
            }
        }
        self.last_qpc = Some(qpc);
        self.prev_arrival = Some(now);
    }

    pub fn hole(&self, frames: usize, fade_out: usize, queued: usize) {
        if self.on {
            let q = if queued == usize::MAX { "after an underrun".to_string() } else { format!("{queued} frames still queued for the fade-out") };
            self.send(format!(
                "event: at qpc {:.1} ms inserted {:.1} ms of silence for lost audio{}",
                wasapi::qpc_now_100ns() as f64 / 10_000.0,
                frames as f64 * 1000.0 / self.rate as f64,
                if fade_out > 0 { format!(", edges faded ({q})") } else { String::new() }
            ));
        }
    }

    fn last_pkt_gap_ms(&self, now: Instant) -> f64 {
        self.prev_arrival.map(|t| (now - t).as_secs_f64() * 1000.0).unwrap_or(0.0)
    }

    fn send(&self, line: String) {
        if let Some(p) = &self.printer {
            let _ = p.send(line);
        }
    }

    pub fn maybe_print(&mut self, o: OutputStats) {
        if !self.on {
            return;
        }
        self.min_queue = self.min_queue.min(o.queued_frames);
        self.max_queue = self.max_queue.max(o.queued_frames);
        if o.underruns > self.seen_underruns {
            self.seen_underruns = o.underruns;
            self.send(format!("event: underrun noticed at qpc {:.1} ms (within one packet)", wasapi::qpc_now_100ns() as f64 / 10_000.0));
        }
        if self.since.elapsed() < Duration::from_secs(1) {
            return;
        }
        let ms = |f: f64| f * 1000.0 / self.rate as f64;
        let line = format!(
            "stats: {} pkts {:.1}-{:.1} ms, max gap {:.1} ms, max capture delay {:.1} ms, discontinuities {} | jitter buffer after push {:.1}-{:.1} ms, underruns {}, silence {:.1} ms, dropped {:.1} ms, device pulled {:.1} ms | avg level {:.1} ms (target {:.1}), speed {:.5}, resampled {:.1} ms",
            self.packets,
            ms(self.min_pkt as f64),
            ms(self.max_pkt as f64),
            self.max_gap.as_secs_f64() * 1000.0,
            self.max_cap_delay_100ns as f64 / 10_000.0,
            self.discontinuities,
            ms(self.min_queue as f64),
            ms(self.max_queue as f64),
            o.underruns - self.prev.underruns,
            ms((o.silent_frames - self.prev.silent_frames) as f64),
            ms((o.dropped_frames - self.prev.dropped_frames) as f64),
            ms((o.pulled_frames - self.prev.pulled_frames) as f64),
            ms(o.avg_level),
            ms(o.target_level),
            o.speed,
            ms((o.corrected_frames - self.prev.corrected_frames) as f64),
        );
        self.send(line);
        self.prev = o;
        self.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_underruns_while_sound_plays_are_dropouts() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut d = Dropouts::new(t0);
        d.packets(at(0), 0);
        d.packets(at(10), 0);
        d.packets(at(40), 1); // a late packet
        d.packets(at(5000), 2); // the sound had ended, a new one starts
        d.packets(at(5010), 2);
        d.restarted();
        d.packets(at(5100), 3);
        assert_eq!(d.report(at(6000)), None, "not a minute yet");
        assert_eq!(d.report(at(60_000)), Some(1));
        assert_eq!(d.report(at(120_000)), None, "nothing new");
    }
}
