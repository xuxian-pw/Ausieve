//! The capture engine: process loopback (EXCLUDE one tree) -> exclusive output, on a
//! background thread. Target and output can be changed while it runs; output failures
//! (device missing, taken exclusively by someone else, unplugged) are reported and
//! retried instead of ending the engine.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::output::Output;
use crate::procs::{self, ProcessWatch};
use crate::stats::{Dropouts, Stats};
use crate::timeline::Timeline;
use crate::wasapi::{self, CaptureStream};

/// Default jitter-buffer start level (see [`Output::open`]). Process loopback delivers
/// 10 ms packets, so this must be > 10. The margin above 10 is what absorbs the few ms
/// of audio that Windows loses whenever any program opens or closes a stream (seen:
/// 4-15 ms per event): with 12 ms that margin is only ~2 ms and the full test suite
/// glitched in 2 of 6 runs, with 20 ms in 0 of 6. End-to-end latency (t6): 12 ms ~29 ms,
/// 20 ms ~36 ms.
///
/// Re-measured after the timeline silence filling (f1c2f76), one full suite each: the
/// margin is still needed, now for late packets during bursts of stream opens/closes
/// (t13). t13 cable glitches / t6 median: 12 ms 15 / 31 ms (t11, t12 fail too),
/// 15 ms 4 / 32 ms, 17 ms 2 / 39 ms, 20 ms 0 / 41 ms.
pub const DEFAULT_BUFFER_MS: u32 = 20;
/// Highest accepted value.
pub const MAX_BUFFER_MS: u32 = 200;
/// Lowest accepted value: below one capture packet the output would underrun constantly.
pub const MIN_BUFFER_MS: u32 = 11;
/// How often a name/path target is checked (to follow exits and restarts).
const RESOLVE_EVERY: Duration = Duration::from_millis(250);
/// Delay between attempts to (re)open a failed output or capture.
const RETRY_EVERY: Duration = Duration::from_secs(2);

/// What to exclude.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// Exclude nothing: pass all system audio through.
    None,
    Pid(u32),
    /// Executable file name, e.g. `Discord.exe` (root process of that name).
    Name(String),
    /// Full executable path (root process running that exe).
    Path(String),
}

impl Target {
    /// The PID to exclude right now, if any.
    pub fn resolve(&self) -> Option<u32> {
        match self {
            Target::None => None,
            Target::Pid(p) => Some(*p),
            Target::Name(n) => procs::find_root(n),
            Target::Path(p) => procs::find_root_by_path(p),
        }
    }

    fn is_dynamic(&self) -> bool {
        matches!(self, Target::Name(_) | Target::Path(_))
    }
}

/// The process a [`Target`] resolved to.
struct Tracked {
    pid: Option<u32>,
    watch: Option<ProcessWatch>,
}

impl Tracked {
    fn find(target: &Target) -> Tracked {
        let pid = target.resolve();
        let watch = if target.is_dynamic() { pid.and_then(ProcessWatch::open) } else { None };
        Tracked { pid, watch }
    }

    /// While the process found last time runs, it stays the target. Searching again would
    /// cost the capture thread several ms each time (a snapshot of all processes), and a
    /// failed query would look like an exit and let the excluded sound through.
    fn is_running(&self) -> bool {
        self.watch.as_ref().is_some_and(|w| w.is_running())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Output opened (`Ok(description)`) or failed (`Err(message)`, will be retried).
    Output(Result<String, String>),
    /// Now excluding this PID's tree (`None`: target not running / nothing selected).
    Target(Option<u32>),
    /// Audio is flowing (sent after each successful (re)start of the streams).
    Running,
    /// Process loopback could not be started (will be retried).
    CaptureError(String),
    /// The output ran dry this many times in the last minute while sound was playing
    /// (sent only if it did).
    Dropouts(u64),
}

enum Cmd {
    SetTarget(Target),
    SetOutput(String),
    SetBuffer(u32),
    SetDither(bool),
    Stop,
}

pub struct Engine {
    tx: Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(target: Target, output: String, on_event: impl FnMut(Event) + Send + 'static) -> Engine {
        Self::start_with(target, output, DEFAULT_BUFFER_MS, on_event)
    }

    /// Like [`Engine::start`] with an explicit jitter-buffer level in ms (clamped to
    /// [`MIN_BUFFER_MS`]..=[`MAX_BUFFER_MS`]). Lower = less latency, higher = more robust under load.
    pub fn start_with(target: Target, output: String, buffer_ms: u32, on_event: impl FnMut(Event) + Send + 'static) -> Engine {
        let (tx, rx) = mpsc::channel();
        let buffer_ms = buffer_ms.clamp(MIN_BUFFER_MS, MAX_BUFFER_MS);
        let thread = std::thread::spawn(move || run(target, output, buffer_ms, rx, on_event));
        Engine { tx, thread: Some(thread) }
    }

    pub fn set_target(&self, t: Target) {
        let _ = self.tx.send(Cmd::SetTarget(t));
    }

    /// Changes the jitter-buffer level (reopens the output, a short gap).
    pub fn set_buffer_ms(&self, ms: u32) {
        let _ = self.tx.send(Cmd::SetBuffer(ms.clamp(MIN_BUFFER_MS, MAX_BUFFER_MS)));
    }

    /// Silence dither on/off (see [`Output::set_dither`]); takes effect immediately.
    pub fn set_dither(&self, on: bool) {
        let _ = self.tx.send(Cmd::SetDither(on));
    }

    pub fn set_output(&self, name: String) {
        let _ = self.tx.send(Cmd::SetOutput(name));
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Why the inner streaming loop ended.
enum Exit {
    Stop,
    /// Reopen everything (output changed or failed).
    Restart,
}

/// Why [`State::idle`] returned.
#[derive(Debug, PartialEq)]
enum Idle {
    Stop,
    /// The time is up: try again.
    Retry,
    /// The output settings changed: reopen the output right away.
    Restart,
}

struct State<F: FnMut(Event)> {
    target: Target,
    output: String,
    buffer_ms: u32,
    dither: bool,
    emit: F,
    last_output: Option<Result<String, String>>,
}

impl<F: FnMut(Event)> State<F> {
    fn report_output(&mut self, r: Result<String, String>) {
        // only report changes, so a retry loop doesn't spam notifications
        if self.last_output.as_ref() != Some(&r) {
            self.last_output = Some(r.clone());
            (self.emit)(Event::Output(r));
        }
    }

    /// Applies a command; returns false on Stop. Sets `*restart` if the output changed.
    fn apply(&mut self, c: Cmd, restart: &mut bool) -> bool {
        match c {
            Cmd::Stop => return false,
            Cmd::SetTarget(t) => self.target = t,
            Cmd::SetDither(d) => self.dither = d,
            Cmd::SetBuffer(b) => {
                if b != self.buffer_ms {
                    self.buffer_ms = b;
                    self.last_output = None;
                    *restart = true;
                }
            }
            Cmd::SetOutput(o) => {
                if o != self.output {
                    self.output = o;
                    self.last_output = None;
                    *restart = true;
                }
            }
        }
        true
    }

    /// Sleeps up to `d`, handling commands.
    fn idle(&mut self, rx: &Receiver<Cmd>, d: Duration) -> Idle {
        let deadline = Instant::now() + d;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(c) => {
                    let mut restart = false;
                    if !self.apply(c, &mut restart) {
                        return Idle::Stop;
                    }
                    if restart {
                        return Idle::Restart;
                    }
                }
                Err(RecvTimeoutError::Timeout) => return Idle::Retry,
                Err(RecvTimeoutError::Disconnected) => return Idle::Stop,
            }
        }
    }
}

fn open_loopback(target: Option<u32>, rate: u32) -> Result<CaptureStream, String> {
    // EXCLUDE mode needs some PID; with nothing to exclude we exclude ourselves, which
    // removes nothing (our only output is an exclusive stream that loopback can't see).
    let pid = target.unwrap_or_else(std::process::id);
    CaptureStream::process_loopback(pid, false, wasapi::LOOPBACK_BUFFER_MS, rate)
        .map_err(|e| format!("process loopback activation (pid {pid}) failed: {e}"))
}

fn run(target: Target, output: String, buffer_ms: u32, rx: Receiver<Cmd>, emit: impl FnMut(Event)) {
    if let Err(e) = wasapi::init_com() {
        let mut emit = emit;
        emit(Event::CaptureError(format!("CoInitializeEx: {e}")));
        return;
    }
    wasapi::boost_thread_priority();
    let mut st = State { target, output, buffer_ms, dither: false, emit, last_output: None };
    loop {
        let out = match Output::open(&st.output, st.buffer_ms) {
            Ok(o) => o,
            Err(e) => {
                st.report_output(Err(e));
                if st.idle(&rx, RETRY_EVERY) == Idle::Stop {
                    return;
                }
                continue;
            }
        };
        out.set_dither(st.dither);
        st.report_output(Ok(out.description.clone()));
        match stream(&mut st, &rx, &out) {
            Exit::Stop => return,
            Exit::Restart => {}
        }
    }
}

fn stream<F: FnMut(Event)>(st: &mut State<F>, rx: &Receiver<Cmd>, out: &Output) -> Exit {
    let rate = out.rate;
    let mut tracked = Tracked::find(&st.target);
    let mut cap = loop {
        match open_loopback(tracked.pid, rate) {
            Ok(c) => break c,
            Err(e) => {
                (st.emit)(Event::CaptureError(e));
                match st.idle(rx, RETRY_EVERY) {
                    Idle::Stop => return Exit::Stop,
                    Idle::Restart => return Exit::Restart,
                    Idle::Retry => {}
                }
                tracked = Tracked::find(&st.target);
            }
        }
    };
    out.set_dither(st.dither); // may have changed while waiting for the capture
    (st.emit)(Event::Target(tracked.pid));
    (st.emit)(Event::Running);

    let mut stats = Stats::new(rate, std::env::var_os("AUSIEVE_STATS").is_some());
    // AUSIEVE_NO_TIMELINE: join packets end to end as before (for A/B comparisons)
    let timeline_on = std::env::var_os("AUSIEVE_NO_TIMELINE").is_none();
    let mut timeline = Timeline::new(rate);
    let mut dropouts = Dropouts::new(Instant::now());
    let mut last_resolve = Instant::now();
    loop {
        // commands
        let mut retarget = false;
        loop {
            match rx.try_recv() {
                Ok(c) => {
                    let before = st.target.clone();
                    let mut restart = false;
                    if !st.apply(c, &mut restart) {
                        return Exit::Stop;
                    }
                    if restart {
                        return Exit::Restart;
                    }
                    retarget |= st.target != before;
                    out.set_dither(st.dither);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return Exit::Stop,
            }
        }
        let check = st.target.is_dynamic() && last_resolve.elapsed() > RESOLVE_EVERY;
        if check {
            last_resolve = Instant::now();
        }
        if retarget || (check && !tracked.is_running()) {
            let before = tracked.pid;
            tracked = Tracked::find(&st.target);
            if tracked.pid != before || retarget {
                drop(cap);
                timeline = Timeline::new(rate);
                dropouts.restarted();
                cap = match open_loopback(tracked.pid, rate) {
                    Ok(c) => c,
                    Err(e) => {
                        (st.emit)(Event::CaptureError(e));
                        return Exit::Restart;
                    }
                };
                (st.emit)(Event::Target(tracked.pid));
            }
        }

        if let Some(e) = out.error() {
            st.report_output(Err(e));
            return match st.idle(rx, RETRY_EVERY) {
                Idle::Stop => Exit::Stop,
                Idle::Retry | Idle::Restart => Exit::Restart,
            };
        }

        // audio
        if cap.wait(Duration::from_millis(50)) {
            let r = cap.read(|p| {
                stats.packet(p.samples.len() / wasapi::CHANNELS, p.qpc_100ns, p.flags);
                if timeline_on {
                    let (hole, s) = timeline.packet(p.samples, p.qpc_100ns);
                    if hole.frames > 0 || hole.fade_out > 0 {
                        let queued = out.push_hole(hole.frames, hole.fade_out);
                        stats.hole(hole.frames, hole.fade_out, queued);
                    }
                    out.push(s);
                } else {
                    out.push(p.samples);
                }
            });
            if let Err(e) = r {
                (st.emit)(Event::CaptureError(format!("capture read: {e}")));
                return Exit::Restart;
            }
            let o = out.stats();
            dropouts.packets(Instant::now(), o.underruns);
            stats.maybe_print(o);
        }
        if let Some(n) = dropouts.report(Instant::now()) {
            (st.emit)(Event::Dropouts(n));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_after(cmds: Vec<Cmd>) -> (Idle, State<impl FnMut(Event)>) {
        let mut st = State { target: Target::None, output: "A".into(), buffer_ms: 20, dither: false, emit: |_| {}, last_output: None };
        let (tx, rx) = mpsc::channel();
        cmds.into_iter().for_each(|c| tx.send(c).unwrap());
        (st.idle(&rx, Duration::from_millis(20)), st)
    }

    #[test]
    fn output_changes_while_waiting_ask_for_a_restart() {
        let (r, st) = idle_after(vec![Cmd::SetOutput("B".into())]);
        assert_eq!((r, st.output.as_str()), (Idle::Restart, "B"));
        assert_eq!(idle_after(vec![Cmd::SetBuffer(30)]).0, Idle::Restart);
        assert_eq!(idle_after(vec![Cmd::SetOutput("A".into())]).0, Idle::Retry, "unchanged");
        let (r, st) = idle_after(vec![Cmd::SetTarget(Target::Pid(7))]);
        assert_eq!((r, st.target), (Idle::Retry, Target::Pid(7)));
        assert_eq!(idle_after(vec![Cmd::Stop]).0, Idle::Stop);
    }
}
