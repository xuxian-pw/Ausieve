//! Shared by the test binaries: helper processes, recorders, and waveform analysis.
//! See `tests/audio.rs` for the signal path and the environment variables.

#![allow(dead_code)] // each test binary uses a part of this

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ausieve::dsp::{tone_level_db, tone_level_db_near};
use ausieve::wasapi::{self, CaptureStream, CHANNELS, SAMPLE_RATE};
use rustfft::{num_complex::Complex, FftPlanner};
use windows::Win32::Media::Audio::{eCapture, eRender};

pub const RATE: f32 = SAMPLE_RATE as f32;
pub const F_EXCLUDED: f32 = 1000.0;
pub const F_KEPT: f32 = 440.0;
/// A tone counts as "present" above this level (tones are generated at -20 dBFS).
pub const PRESENT_DB: f32 = -45.0;
pub const REQUIRED_SUPPRESSION_DB: f32 = 40.0;
pub const EXCLUDED_NAME: &str = "excluded_app.exe";

pub fn cable_name() -> String {
    std::env::var("AUSIEVE_CABLE").unwrap_or_else(|_| "Line 1 (Virtual Audio Cable)".into())
}

pub fn tone_device() -> Option<String> {
    std::env::var("AUSIEVE_TONE_DEVICE").ok().filter(|s| !s.is_empty())
}

/// Capture buffer of the test's own loopback recorders (default: the same as capture's,
/// AUSIEVE_RAW_BUFFER_MS to compare).
pub fn raw_buffer_ms() -> i64 {
    std::env::var("AUSIEVE_RAW_BUFFER_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(wasapi::LOOPBACK_BUFFER_MS)
}

pub fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    static WARM: OnceLock<()> = OnceLock::new();
    let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    WARM.get_or_init(warm_up);
    g
}

/// Some security software (seen with ESET) plays an alert sound on the default output
/// the first time a new executable opens a recording device. Process loopback captures
/// that sound into every measurement. So, once per test process: open the cable's
/// recording side, then wait until the whole system output has been silent for 0.5 s
/// (at most 10 s) before any test starts.
pub fn warm_up() {
    drop(record(Source::Cable, 200).join());
    let t0 = Instant::now();
    let mut quiet_since: Option<Instant> = None;
    while t0.elapsed() < Duration::from_secs(10) {
        let r = record(Source::ProcessLoopback(std::process::id()), 250).join().unwrap();
        if ausieve::dsp::rms_db(&r.samples) < -90.0 {
            let q = *quiet_since.get_or_insert_with(Instant::now);
            if q.elapsed() >= Duration::from_millis(500) {
                break;
            }
        } else {
            quiet_since = None;
        }
    }
    if t0.elapsed() > Duration::from_millis(1500) {
        println!("[warm-up] waited {:?} for other system sounds to stop", t0.elapsed());
    }
}

// ---------------------------------------------------------------------------
// child processes
// ---------------------------------------------------------------------------

/// A spawned helper process whose stdout lines are collected; killed on drop.
pub struct Proc {
    pub child: Child,
    pub lines: Receiver<String>,
    pub seen: Vec<String>,
}

impl Proc {
    pub fn spawn(exe: &Path, args: &[&str]) -> Proc {
        let mut cmd = Command::new(exe);
        cmd.args(args);
        Proc::spawn_cmd(cmd)
    }

    pub fn spawn_cmd(mut cmd: Command) -> Proc {
        let mut child = cmd
            .stdout(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {cmd:?}: {e}"));
        let out = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        Proc { child, lines, seen: Vec::new() }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Waits for a stdout line starting with `prefix`; returns the rest of the line.
    pub fn wait_line(&mut self, prefix: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(l) => {
                    self.seen.push(l.clone());
                    if let Some(rest) = l.strip_prefix(prefix) {
                        return rest.trim().to_string();
                    }
                }
                Err(_) => panic!(
                    "timed out waiting for {prefix:?}; output so far: {:?}; exit: {:?}",
                    self.seen,
                    self.child.try_wait()
                ),
            }
        }
    }

    /// Waits until `capture` reports `TARGET <pid>` (also accepts an earlier such line).
    pub fn wait_target(&mut self, pid: u32, timeout: Duration) {
        let want = format!("TARGET {pid}");
        if self.seen.iter().any(|l| *l == want) {
            return;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                panic!("capture never targeted pid {pid}; output: {:?}", self.seen);
            }
            if self.wait_line("TARGET", left) == pid.to_string() {
                return;
            }
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn tone_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tone"))
}

/// A copy of `tone.exe` under a unique name, so exclusion by *name* can be tested while
/// the "kept" tone keeps running as tone.exe.
pub fn excluded_exe() -> PathBuf {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| {
        let dst = Path::new(env!("CARGO_TARGET_TMPDIR")).join(EXCLUDED_NAME);
        if let Err(e) = std::fs::copy(tone_exe(), &dst) {
            // a stale copy may still be running from an aborted run; it is identical
            assert!(dst.exists(), "copy tone.exe -> {dst:?}: {e}");
        }
        dst
    })
    .clone()
}

pub fn start_tone(exe: &Path, freq: f32, extra: &[&str]) -> Proc {
    let f = freq.to_string();
    let dev = tone_device();
    let mut args = vec![f.as_str()];
    args.extend_from_slice(extra);
    if let Some(d) = &dev {
        args.extend(["--device", d.as_str()]);
    }
    let mut p = Proc::spawn(exe, &args);
    p.wait_line("PLAYING", Duration::from_secs(5));
    p
}

/// A process that never opens an audio stream: the exclusion target for "exclude nothing".
pub fn start_dummy() -> Proc {
    start_tone(&tone_exe(), 0.0, &["--silent", "--duration", "60000"])
}

pub fn start_capture(args: &[&str]) -> Proc {
    start_capture_env(args, &[])
}

pub fn start_capture_env(args: &[&str], env: &[(&str, &str)]) -> Proc {
    let cable = cable_name();
    let mut all: Vec<&str> = args.to_vec();
    all.extend(["--output", cable.as_str()]);
    let buf = std::env::var("AUSIEVE_BUFFER_MS").unwrap_or_default();
    if !buf.is_empty() {
        all.extend(["--buffer-ms", buf.as_str()]);
    }
    // AUSIEVE_CAPTURE_EXE: run the tests against another build (A/B comparisons)
    let exe = std::env::var_os("AUSIEVE_CAPTURE_EXE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_capture")));
    let mut cmd = Command::new(&exe);
    cmd.args(&all).envs(env.iter().copied());
    let mut p = Proc::spawn_cmd(cmd);
    p.wait_line("READY", Duration::from_secs(5));
    p
}

// ---------------------------------------------------------------------------
// recording
// ---------------------------------------------------------------------------

/// A mono recording placed on the QPC timeline.
pub struct Recording {
    pub samples: Vec<f32>,
    /// QPC time (100 ns units) of `samples[0]`.
    pub start_qpc: u64,
    /// Recorder-side gaps (>2 ms holes or DATA_DISCONTINUITY flags): if non-zero, a
    /// glitch may be the recorder's, not capture's.
    pub gaps: usize,
}

#[derive(Clone, Copy)]
pub enum Source {
    /// The recording side of the virtual cable (what RustDesk would read).
    Cable,
    /// Loopback of the tone device: what the user actually hears.
    Local,
    /// Raw process loopback excluding this PID's tree: exactly what capture receives.
    ProcessLoopback(u32),
}

/// Starts recording in a background thread; returns once the stream is running.
pub fn record(src: Source, ms: u64) -> JoinHandle<Recording> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let h = thread::spawn(move || {
        wasapi::init_com().unwrap();
        let mut cap = match src {
            Source::Cable => {
                let dev = wasapi::find_device(&cable_name(), eCapture).unwrap();
                CaptureStream::from_device(&dev, false, raw_buffer_ms()).unwrap()
            }
            Source::Local => {
                let dev = match tone_device() {
                    Some(n) => wasapi::find_device(&n, eRender).unwrap(),
                    None => wasapi::default_device(eRender).unwrap(),
                };
                CaptureStream::from_device(&dev, true, raw_buffer_ms()).unwrap()
            }
            Source::ProcessLoopback(pid) => CaptureStream::process_loopback(pid, false, raw_buffer_ms(), SAMPLE_RATE).unwrap(),
        };
        ready_tx.send(()).unwrap();
        let mut samples: Vec<f32> = Vec::new();
        let mut start_qpc: Option<u64> = None;
        let mut gaps = 0usize;
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            cap.wait(Duration::from_millis(50));
            cap.read(|p| {
                let base = *start_qpc.get_or_insert(p.qpc_100ns);
                // Place packets by timestamp. Small jitter is ignored; real gaps (loopback
                // delivers nothing while nothing plays) become zeros.
                let at = (p.qpc_100ns.saturating_sub(base) as f64 * RATE as f64 / 1e7).round() as usize;
                if at > samples.len() + 96 {
                    samples.resize(at, 0.0);
                    if base != p.qpc_100ns {
                        gaps += 1;
                    }
                }
                if p.flags & wasapi::BUFFERFLAGS_DISCONTINUITY != 0 && base != p.qpc_100ns {
                    gaps += 1;
                }
                samples.extend(p.samples.chunks(CHANNELS).map(|f| f.iter().sum::<f32>() / CHANNELS as f32));
            })
            .unwrap();
        }
        Recording { samples, start_qpc: start_qpc.unwrap_or(0), gaps }
    });
    ready_rx.recv_timeout(Duration::from_secs(5)).expect("recorder did not start");
    h
}

/// Records the cable and the local output at the same time.
pub fn record_both(ms: u64) -> (JoinHandle<Recording>, JoinHandle<Recording>) {
    (record(Source::Cable, ms), record(Source::Local, ms))
}

/// Records the cable and the local output for `ms`, repeating the measurement (up to 3
/// times) if a *recorder* had gaps: then the instrument glitched, not capture.
pub fn record_both_valid(label: &str, ms: u64) -> (Recording, Recording) {
    for attempt in 1..=3 {
        let (c, l) = record_both(ms);
        let (c, l) = (c.join().unwrap(), l.join().unwrap());
        if c.gaps == 0 {
            return (c, l);
        }
        println!("[{label}] attempt {attempt}: cable recorder had {} gaps; measurement discarded", c.gaps);
    }
    panic!("[{label}] cable recorder kept having gaps");
}

pub fn levels(r: &Recording) -> (f32, f32) {
    // +-0.6 %: capture may run its drift correction (at most 0.5 %) after an audio loss;
    // for the excluded tone, searching a band only makes the check stricter
    (tone_level_db_near(&r.samples, RATE, F_KEPT, 0.006), tone_level_db_near(&r.samples, RATE, F_EXCLUDED, 0.006))
}

/// Records 1 s and checks: the excluded tone is audible locally but ≥40 dB below the kept
/// tone in the cable, and the kept tone is present in the cable.
pub fn assert_excluded(label: &str) {
    let (cable, local) = record_both_valid(label, 1000);
    let (k, x) = levels(&cable);
    let (lk, lx) = levels(&local);
    println!(
        "[{label}] cable: {F_KEPT} Hz {k:.1} dB, {F_EXCLUDED} Hz {x:.1} dB (suppression {:.1} dB) | local: {F_KEPT} Hz {lk:.1} dB, {F_EXCLUDED} Hz {lx:.1} dB",
        k - x
    );
    assert!(lx > PRESENT_DB, "[{label}] excluded tone is not even playing locally ({lx:.1} dB)");
    assert!(k > PRESENT_DB, "[{label}] kept tone missing from cable ({k:.1} dB)");
    assert!(
        k - x >= REQUIRED_SUPPRESSION_DB,
        "[{label}] excluded tone only {:.1} dB below kept tone (need {REQUIRED_SUPPRESSION_DB})",
        k - x
    );
}

/// Shifts `r` onto the timeline of `reference` (same start time) using QPC timestamps.
pub fn align_to(r: &Recording, reference: &Recording) -> Vec<f32> {
    let off = ((r.start_qpc as i128 - reference.start_qpc as i128) as f64 * RATE as f64 / 1e7).round() as i64;
    if off >= 0 {
        let mut v = vec![0.0; off as usize];
        v.extend_from_slice(&r.samples);
        v
    } else {
        r.samples.get((-off) as usize..).unwrap_or(&[]).to_vec()
    }
}

/// Lag (in samples, 0..=max_lag) at which `delayed` best matches `reference`, and the
/// normalised correlation coefficient at that lag.
pub fn xcorr_lag(reference: &[f32], delayed: &[f32], max_lag: usize) -> (usize, f32) {
    let n = (reference.len() + delayed.len()).next_power_of_two();
    let mut planner = FftPlanner::<f32>::new();
    let fwd = planner.plan_fft_forward(n);
    let inv = planner.plan_fft_inverse(n);
    let to_c = |x: &[f32]| {
        let mut v: Vec<Complex<f32>> = x.iter().map(|&s| Complex::new(s, 0.0)).collect();
        v.resize(n, Complex::new(0.0, 0.0));
        v
    };
    let (mut a, mut b) = (to_c(reference), to_c(delayed));
    fwd.process(&mut a);
    fwd.process(&mut b);
    let mut c: Vec<Complex<f32>> = a.iter().zip(&b).map(|(x, y)| x.conj() * y).collect();
    inv.process(&mut c);
    let ea: f32 = reference.iter().map(|v| v * v).sum();
    let eb: f32 = delayed.iter().map(|v| v * v).sum();
    let norm = (ea * eb).sqrt() * n as f32;
    let (lag, peak) = (0..=max_lag.min(n - 1))
        .map(|k| (k, c[k].re))
        .fold((0, f32::MIN), |m, x| if x.1 > m.1 { x } else { m });
    (lag, peak / norm)
}

pub fn envelope(x: &[f32], win: usize, freq: f32) -> Vec<f32> {
    x.chunks(win).map(|c| tone_level_db(c, RATE, freq)).collect()
}

/// Glitches in a recording of one pure sine of frequency `freq`: times (ms from the
/// start of `x`) where the 2nd-order sine predictor residual
/// `x[n] - 2cos(w)x[n-1] + x[n-2]` (≈0 for a clean sine) exceeds `thresh`. Hits closer
/// than 5 ms are merged into one event. Returns (event times, residual floor in dB).
pub fn sine_glitches(x: &[f32], freq: f32, thresh: f32) -> (Vec<f32>, f32) {
    let c = 2.0 * (2.0 * std::f32::consts::PI * freq / RATE).cos();
    let mut events: Vec<f32> = Vec::new();
    let mut last: Option<usize> = None;
    let mut sum = 0.0f64;
    for n in 2..x.len() {
        let r = (x[n] - c * x[n - 1] + x[n - 2]).abs();
        sum += (r as f64) * (r as f64);
        if r > thresh {
            // (the first exceedance is an event too; an earlier version missed it)
            if last.is_none_or(|l| n - l > RATE as usize / 200) {
                events.push(n as f32 * 1000.0 / RATE);
            }
            last = Some(n);
        }
    }
    let floor = ausieve::dsp::to_db((sum / x.len().max(1) as f64).sqrt() as f32);
    (events, floor)
}

/// The 5 largest sine-predictor residuals (one per 5 ms), as "time ms:value", time
/// offset by `offset_ms`: shows near-misses below the glitch threshold too.
pub fn top_residuals(x: &[f32], freq: f32, offset_ms: f32) -> String {
    let c = 2.0 * (2.0 * std::f32::consts::PI * freq / RATE).cos();
    let win = RATE as usize / 200;
    let mut peaks: Vec<(f32, usize)> = (2..x.len())
        .collect::<Vec<_>>()
        .chunks(win)
        .map(|ch| ch.iter().map(|&n| ((x[n] - c * x[n - 1] + x[n - 2]).abs(), n)).fold((0.0, 0), |m, v| if v.0 > m.0 { v } else { m }))
        .collect();
    peaks.sort_by(|a, b| b.0.total_cmp(&a.0));
    peaks.iter().take(5).map(|(v, n)| format!("{:.0}:{v:.4}", *n as f32 * 1000.0 / RATE + offset_ms)).collect::<Vec<_>>().join(" ")
}

/// Cable glitches that the raw process-loopback reference does not explain (cable on the
/// raw recording's timeline; a reference step 0..60 ms earlier explains a cable glitch).
/// Returns (unexplained glitch times in ms, report line).
pub fn unexplained_glitches(cable: &Recording, raw: &Recording, freq: f32) -> (Vec<f32>, String) {
    let thresh = 0.005;
    let cable_al = align_to(cable, raw);
    let onset = cable_al.iter().position(|v| v.abs() > 0.01).expect("sine never reached the cable");
    let raw_onset = raw.samples.iter().position(|v| v.abs() > 0.01).expect("sine never reached process loopback");
    // Only judge the cable while the source is still playing: the sine's own (abrupt)
    // end is not a glitch, and the reference may miss its last packet.
    let raw_end = raw.samples.iter().rposition(|v| v.abs() > 0.01).unwrap_or(raw.samples.len());
    let cable_end = (raw_end.saturating_sub(RATE as usize / 200)).clamp(onset, cable_al.len());
    let ms = |i: usize| i as f32 * 1000.0 / RATE;
    let (rg, rfloor) = sine_glitches(&raw.samples[raw_onset..raw_end], freq, thresh);
    let rg: Vec<f32> = rg.iter().filter(|&&t| t > 2.0).map(|t| t + ms(raw_onset)).collect();
    let (cg, cfloor) = sine_glitches(&cable_al[onset..cable_end], freq, thresh);
    let cg: Vec<f32> = cg.iter().filter(|&&t| t > 2.0).map(|t| t + ms(onset)).collect();
    let ours: Vec<f32> = cg.iter().cloned().filter(|&t| !rg.iter().any(|&r| r <= t + 5.0 && r >= t - 60.0)).collect();
    let first = cable_al[onset..].iter().take(RATE as usize / 1000).fold(0.0f32, |m, v| m.max(v.abs()));
    let report = format!(
        "raw loopback: {} steps, floor {rfloor:.1} dB, top residuals {} | cable: starts {:.1} ms after raw loopback, peak in its first 1 ms {first:.3} (sine amplitude 0.1), {} events {:?}, floor {cfloor:.1} dB, top residuals {} | unexplained: {} {:?} | times relative to qpc {:.1} ms",
        rg.len(),
        top_residuals(&raw.samples[(raw_onset + 96).min(raw_end)..raw_end], freq, ms(raw_onset + 96)),
        ms(onset) - ms(raw_onset),
        cg.len(),
        &cg[..cg.len().min(8)],
        top_residuals(&cable_al[(onset + 96).min(cable_end)..cable_end], freq, ms(onset + 96)),
        ours.len(),
        &ours[..ours.len().min(8)],
        raw.start_qpc as f64 / 1e4
    );
    (ours, report)
}

/// A recording with its packet log, samples appended contiguously (no timestamp
/// placement): shows both lost audio (timestamp steps) and waveform jumps.
pub struct PacketRec {
    pub samples: Vec<f32>,
    /// (qpc 100 ns, frames, flags) per packet.
    pub log: Vec<(u64, usize, u32)>,
}

impl PacketRec {
    /// Packets whose timestamp is more than 1 ms past the end of the previous one:
    /// (sample index in `samples`, qpc ms, missing ms).
    pub fn timestamp_gaps(&self) -> Vec<(usize, f64, f64)> {
        let mut pos = 0usize;
        let mut out = Vec::new();
        for i in 0..self.log.len() {
            if i > 0 {
                let (q0, n0, _) = self.log[i - 1];
                let expect = q0 as f64 + n0 as f64 * 1e7 / RATE as f64;
                let missing = (self.log[i].0 as f64 - expect) / 1e4;
                if missing > 1.0 {
                    out.push((pos, self.log[i].0 as f64 / 1e4, missing));
                }
            }
            pos += self.log[i].1;
        }
        out
    }
    pub fn flagged(&self) -> usize {
        self.log.iter().skip(1).filter(|p| p.2 & wasapi::BUFFERFLAGS_DISCONTINUITY != 0).count()
    }
}

pub fn record_packets(src: Source, ms: u64) -> JoinHandle<PacketRec> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let h = thread::spawn(move || {
        wasapi::init_com().unwrap();
        let mut cap = match src {
            Source::Cable => CaptureStream::from_device(&wasapi::find_device(&cable_name(), eCapture).unwrap(), false, raw_buffer_ms()).unwrap(),
            Source::Local => {
                let dev = match tone_device() {
                    Some(n) => wasapi::find_device(&n, eRender).unwrap(),
                    None => wasapi::default_device(eRender).unwrap(),
                };
                CaptureStream::from_device(&dev, true, raw_buffer_ms()).unwrap()
            }
            Source::ProcessLoopback(pid) => CaptureStream::process_loopback(pid, false, raw_buffer_ms(), SAMPLE_RATE).unwrap(),
        };
        ready_tx.send(()).unwrap();
        let mut r = PacketRec { samples: Vec::new(), log: Vec::new() };
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            cap.wait(Duration::from_millis(50));
            cap.read(|p| {
                r.log.push((p.qpc_100ns, p.samples.len() / CHANNELS, p.flags));
                r.samples.extend(p.samples.chunks(CHANNELS).map(|f| f.iter().sum::<f32>() / CHANNELS as f32));
            })
            .unwrap();
        }
        r
    });
    ready_rx.recv_timeout(Duration::from_secs(5)).expect("recorder did not start");
    h
}

/// Opens and closes a short shared-mode stream on the tone device `n` times, every
/// `every_ms`, like rapid clicks on the volume slider (each click plays a new ding).
/// `beep`: the stream plays a short 3 kHz blip instead of silence. Returns the open
/// times (qpc ms).
pub fn rapid_streams(n: usize, every_ms: u64, beep: bool) -> Vec<f64> {
    wasapi::init_com().unwrap();
    let dev = match tone_device() {
        Some(d) => wasapi::find_device(&d, eRender).unwrap(),
        None => wasapi::default_device(eRender).unwrap(),
    };
    let mut opened = Vec::new();
    for _ in 0..n {
        let t = Instant::now();
        opened.push(wasapi::qpc_now_100ns() as f64 / 1e4);
        let s = wasapi::RenderStream::open(&dev, 50).unwrap();
        let len = (RATE * 0.04) as usize;
        let buf: Vec<f32> = (0..len)
            .flat_map(|i| {
                let v = if beep { 0.05 * (2.0 * std::f32::consts::PI * 3000.0 * i as f32 / RATE).sin() } else { 0.0 };
                [v; CHANNELS]
            })
            .collect();
        s.write(&buf).unwrap();
        s.start().unwrap();
        thread::sleep(Duration::from_millis(60));
        drop(s);
        if let Some(rest) = Duration::from_millis(every_ms).checked_sub(t.elapsed()) {
            thread::sleep(rest);
        }
    }
    opened
}
