//! End-to-end tests on real audio devices (no mocks).
//!
//! Signal path under test:
//!
//! ```text
//! tone.exe A (1000 Hz, excluded) ─┐
//! tone.exe B ( 440 Hz, kept)     ─┼─► tone device (default playback, or AUSIEVE_TONE_DEVICE)
//!                                 │
//!            process loopback (EXCLUDE A's tree) ─► capture.exe ─► cable playback (exclusive)
//!                                                                     │
//!                                       tests record the cable's recording side ◄┘
//! ```
//!
//! Processes are marked with distinct sine frequencies and measured with a Goertzel
//! filter / cross-correlation. As a reference, the tests also record a loopback of the
//! tone device ("local output" = what the user hears).
//!
//! Tests share the audio devices, so they are serialised by a global lock.
//! Run with `cargo test -- --nocapture` to see the measured values.
//!
//! Environment variables:
//! * `AUSIEVE_CABLE`        cable name (default `Line 1 (Virtual Audio Cable)`)
//! * `AUSIEVE_TONE_DEVICE`  playback device for the test tones (default: system
//!   default). Pointing this at a spare cable (e.g. `Line 2 (Virtual Audio Cable)`) makes
//!   the tests silent and avoids the endpoint's sound enhancements.
//! * `AUSIEVE_MAX_LATENCY_MS` latency threshold (default 50)
//! * `AUSIEVE_DUMP=1`       print 10 ms envelopes in the feedback test

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use ausieve::config::Config;
use ausieve::engine::{Engine, Event, Target};
use common::*;

/// 1. Exclusion works: with A (1000 Hz) excluded by PID, the cable carries B (440 Hz)
/// and A is ≥40 dB below it.
#[test]
fn t1_exclusion_by_pid() {
    let _g = serial();
    let a = start_tone(&excluded_exe(), F_EXCLUDED, &["--duration", "8000"]);
    let _b = start_tone(&tone_exe(), F_KEPT, &["--duration", "8000"]);
    let pid = a.pid().to_string();
    let mut cap = start_capture(&["--exclude-pid", &pid]);
    cap.wait_target(a.pid(), Duration::from_secs(1));
    // first test after a build: give the freshly opened exclusive stream time to settle
    thread::sleep(Duration::from_millis(600));
    assert_excluded("t1 exclude pid");
}

/// 2. Control: excluding an unrelated silent process, both tones reach the cable.
#[test]
fn t2_control_nothing_excluded() {
    let _g = serial();
    let dummy = start_dummy();
    let _a = start_tone(&excluded_exe(), F_EXCLUDED, &["--duration", "8000"]);
    let _b = start_tone(&tone_exe(), F_KEPT, &["--duration", "8000"]);
    let pid = dummy.pid().to_string();
    let _cap = start_capture(&["--exclude-pid", &pid]);
    thread::sleep(Duration::from_millis(300));
    let (cable, local) = record_both_valid("t2 control", 1000);
    let (k, x) = levels(&cable);
    let (lk, lx) = levels(&local);
    println!("[t2 control] cable: {F_KEPT} Hz {k:.1} dB, {F_EXCLUDED} Hz {x:.1} dB | local: {lk:.1} dB, {lx:.1} dB");
    assert!(k > PRESENT_DB, "440 Hz missing from cable ({k:.1} dB)");
    assert!(x > PRESENT_DB, "1000 Hz missing from cable although nothing relevant is excluded ({x:.1} dB)");
    // the cable should carry the same levels the user hears (unity gain path)
    assert!((k - lk).abs() < 3.0 && (x - lx).abs() < 3.0, "cable level differs from local output by >3 dB");
}

/// 3. No feedback loop: capture must not re-capture its own output into the cable.
///
/// B plays a 200 ms burst. A loop would make the cable louder than the local output and
/// keep ringing after the local output has gone quiet. The local output is the reference
/// because endpoint enhancements (e.g. "Microsoft Audio Home Theater Effects") may add a
/// reverb tail to the source itself, which process loopback captures post-effect; with a
/// clean tone device the reference ends exactly 200 ms after it starts.
#[test]
fn t3_no_feedback_loop() {
    let _g = serial();
    let dummy = start_dummy();
    let pid = dummy.pid().to_string();
    let _cap = start_capture(&["--exclude-pid", &pid]);
    let (cable, local) = record_both(3500);
    let _b = start_tone(&tone_exe(), F_KEPT, &["--delay", "500", "--burst", "200", "--duration", "3000"]);
    let (cable, local) = (cable.join().unwrap(), local.join().unwrap());

    let win = (RATE / 100.0) as usize; // 10 ms
    let cable_al = align_to(&cable, &local);
    let env_c = envelope(&cable_al, win, F_KEPT);
    let env_l = envelope(&local.samples, win, F_KEPT);
    if std::env::var("AUSIEVE_DUMP").is_ok() {
        let f = |e: &[f32]| e.iter().map(|v| format!("{v:.0}")).collect::<Vec<_>>().join(" ");
        println!("[t3] local 10 ms envelope: {}", f(&env_l));
        println!("[t3] cable 10 ms envelope: {}", f(&env_c));
    }
    let max = |e: &[f32]| e.iter().cloned().fold(-300.0f32, f32::max);
    let (peak_c, peak_l) = (max(&env_c), max(&env_l));
    assert!(peak_l > PRESENT_DB, "burst not audible locally (peak {peak_l:.1} dB)");
    assert!(peak_c > PRESENT_DB, "burst never arrived in the cable (peak {peak_c:.1} dB)");
    let start_l = env_l.iter().position(|&l| l > peak_l - 10.0).unwrap();
    let on_l = env_l.iter().rposition(|&l| l > peak_l - 10.0).unwrap() - start_l + 1;
    let on_c = env_c.iter().rposition(|&l| l > peak_c - 10.0).unwrap() - env_c.iter().position(|&l| l > peak_c - 10.0).unwrap() + 1;
    // end of the audible local signal (last window within 50 dB of its peak)
    let end_l = env_l.iter().rposition(|&l| l > peak_l - 50.0).unwrap();
    let end_c = env_c.iter().rposition(|&l| l > peak_c - 50.0).unwrap();
    let tail_from = end_l + 8; // 80 ms after the local signal ended
    let tail_c = max(env_c.get(tail_from..).unwrap_or(&[]));
    let clean_source = end_l - start_l < 30;
    println!(
        "[t3 no feedback] local: peak {peak_l:.1} dB, {on_l}0 ms within 10 dB of peak, audible (>-50 dB rel) for {}0 ms{} | cable: peak {peak_c:.1} dB, {on_c}0 ms within 10 dB, went quiet {}0 ms after local did; cable max from +80 ms: {tail_c:.1} dB ({:.1} dB rel)",
        end_l - start_l + 1,
        if clean_source { "" } else { " (tone device adds a tail: endpoint enhancements)" },
        end_c as i64 - end_l as i64,
        tail_c - peak_c,
    );
    assert!(peak_c < peak_l + 3.0, "cable peak {peak_c:.1} dB exceeds local {peak_l:.1} dB: audio is recirculating");
    assert!(on_c <= on_l + 4, "burst lasted {on_c}0 ms in the cable but {on_l}0 ms locally: audio is recirculating");
    assert!(
        tail_c < peak_c - 50.0,
        "cable still at {tail_c:.1} dB ({:.1} dB rel) 80 ms after local output went quiet: feedback loop",
        tail_c - peak_c
    );
}

/// 4. Process restart: excluded by *name*, A is killed and restarted (new PID) and is
/// still excluded.
#[test]
fn t4_exclusion_survives_restart() {
    let _g = serial();
    let a1 = start_tone(&excluded_exe(), F_EXCLUDED, &["--duration", "15000"]);
    let _b = start_tone(&tone_exe(), F_KEPT, &["--duration", "15000"]);
    let mut cap = start_capture(&["--exclude-name", EXCLUDED_NAME]);
    cap.wait_target(a1.pid(), Duration::from_secs(1));
    thread::sleep(Duration::from_millis(300));
    assert_excluded("t4 before restart");

    let old = a1.pid();
    drop(a1); // kill
    let a2 = start_tone(&excluded_exe(), F_EXCLUDED, &["--duration", "15000"]);
    assert_ne!(old, a2.pid());
    let t = Instant::now();
    cap.wait_target(a2.pid(), Duration::from_secs(3));
    println!("[t4] capture re-targeted {old} -> {} after {:?}", a2.pid(), t.elapsed());
    thread::sleep(Duration::from_millis(300));
    assert_excluded("t4 after restart");
}

/// 5. Child process plays: A only spawns a child that makes the sound; excluding A's
/// (root) process tree by name still removes it.
#[test]
fn t5_exclusion_covers_child_process() {
    let _g = serial();
    let a = start_tone(&excluded_exe(), F_EXCLUDED, &["--spawn-child", "--duration", "8000"]);
    let child: u32 = a
        .seen
        .iter()
        .find_map(|l| l.strip_prefix("CHILD "))
        .and_then(|s| s.trim().parse().ok())
        .expect("no CHILD line");
    let player: u32 = a.seen.last().and_then(|l| l.strip_prefix("PLAYING ")).unwrap().trim().parse().unwrap();
    assert_eq!(player, child, "the child, not the parent, must be the one playing");
    let _b = start_tone(&tone_exe(), F_KEPT, &["--duration", "8000"]);
    let mut cap = start_capture(&["--exclude-name", EXCLUDED_NAME]);
    cap.wait_target(a.pid(), Duration::from_secs(1));
    println!("[t5] root {} (silent) -> child {child} (playing); capture excludes root", a.pid());
    thread::sleep(Duration::from_millis(300));
    assert_excluded("t5 child process");
}

/// 6. Latency: a 30 ms burst is cross-correlated between the local output and the cable
/// (both on the QPC clock). Reports the added end-to-end latency of capture.
#[test]
fn t6_latency() {
    let _g = serial();
    let max_ms: f32 = std::env::var("AUSIEVE_MAX_LATENCY_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(50.0);
    let dummy = start_dummy();
    let pid = dummy.pid().to_string();
    let _cap = start_capture(&["--exclude-pid", &pid]);
    thread::sleep(Duration::from_millis(300));
    let mut results = Vec::new();
    // AUSIEVE_T6_DELAY_MS: time between the burst's stream opening and the burst
    let delay: u64 = std::env::var("AUSIEVE_T6_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(500);
    let (d, dur) = (delay.to_string(), (delay + 1000).to_string());
    for round in 0..3 {
        let (cable, local) = record_both(delay + 1300);
        let _b = start_tone(&tone_exe(), F_EXCLUDED, &["--delay", &d, "--burst", "30", "--duration", &dur]);
        let (cable, local) = (cable.join().unwrap(), local.join().unwrap());
        let cable_al = align_to(&cable, &local);
        let (lag, coef) = xcorr_lag(&local.samples, &cable_al, (RATE * 0.3) as usize);
        let ms = lag as f32 * 1000.0 / RATE;
        println!("[t6 latency] round {round}: {ms:.1} ms (correlation {coef:.2})");
        assert!(coef > 0.5, "burst not found in cable (correlation {coef:.2})");
        results.push(ms);
    }
    results.sort_by(f32::total_cmp);
    let median = results[1];
    println!("[t6 latency] median {median:.1} ms, all {results:?} (threshold {max_ms} ms)");
    assert!(median < max_ms, "end-to-end latency {median:.1} ms >= {max_ms} ms");
}

/// Copies tone.exe to `<tmp>/<dir>/same_name.exe`.
fn same_name_copy(dir: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(dir);
    std::fs::create_dir_all(&d).unwrap();
    let dst = d.join("same_name.exe");
    if let Err(e) = std::fs::copy(tone_exe(), &dst) {
        assert!(dst.exists(), "copy tone.exe -> {dst:?}: {e}");
    }
    dst
}

/// 7. Exclusion by full path: two programs with the same file name in different folders;
/// only the one whose path is given is excluded (by-name matching could not tell them
/// apart). Then the excluded program restarts and is still excluded.
#[test]
fn t7_exclusion_by_path() {
    let _g = serial();
    let excluded = same_name_copy("path_a");
    let kept = same_name_copy("path_b");
    let a = start_tone(&excluded, F_EXCLUDED, &["--duration", "15000"]);
    let _b = start_tone(&kept, F_KEPT, &["--duration", "15000"]);
    let path = excluded.to_str().unwrap();
    let mut cap = start_capture(&["--exclude-path", path]);
    cap.wait_target(a.pid(), Duration::from_secs(1));
    thread::sleep(Duration::from_millis(300));
    assert_excluded("t7 exclude path");

    let old = a.pid();
    drop(a);
    let a2 = start_tone(&excluded, F_EXCLUDED, &["--duration", "15000"]);
    cap.wait_target(a2.pid(), Duration::from_secs(3));
    println!("[t7] re-targeted {old} -> {} after restart", a2.pid());
    thread::sleep(Duration::from_millis(300));
    assert_excluded("t7 after restart");
}

// ---------------------------------------------------------------------------
// tray app
// ---------------------------------------------------------------------------

mod tray_win {
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE, WM_COMMAND};

    /// The tray's hidden top-level window.
    pub fn find() -> Option<HWND> {
        unsafe { FindWindowW(w!("ausieve-tray"), None).ok() }
    }
    /// Same command IDs as the tray menu (see src/bin/Ausieve.rs).
    pub const ID_NONE: usize = 1;
    pub const ID_PROGRAM: usize = 1000;
    pub fn command(h: HWND, id: usize) {
        unsafe { PostMessageW(Some(h), WM_COMMAND, WPARAM(id), LPARAM(0)).unwrap() }
    }
    /// Simulates a right click on the tray icon (opens the real popup menu), then
    /// cancels the menu. Exercises menu construction; the click itself is not automated.
    pub fn open_and_cancel_menu(h: HWND) {
        const WM_TRAY: u32 = 0x8000 + 1; // WM_APP + 1, see Ausieve.rs
        const WM_RBUTTONUP: isize = 0x0205;
        const WM_CANCELMODE: u32 = 0x001F;
        unsafe {
            PostMessageW(Some(h), WM_TRAY, WPARAM(0), LPARAM(WM_RBUTTONUP)).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(700));
            let _ = PostMessageW(Some(h), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    pub fn close(h: HWND) {
        unsafe {
            let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn wait_config(path: &Path, want_selected: Option<&str>) -> Config {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let c = Config::load(path).unwrap();
        if c.selected.as_deref() == want_selected || Instant::now() > deadline {
            return c;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// 8. Tray app: restores a saved config on start (excludes the saved program by path),
/// and switching the selection (same command IDs the menu sends) takes effect
/// immediately and is written back to the config file. The menu itself and the file
/// picker are not automated.
#[test]
fn t8_tray_restores_config_and_switches() {
    let _g = serial();
    assert!(tray_win::find().is_none(), "a tray instance is already running; quit it before running the tests");
    let excluded = same_name_copy("tray_a");
    let excluded_s = excluded.to_str().unwrap().to_string();
    let cfg_path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("tray_cfg").join("config.toml");
    let mut cfg = Config { output: cable_name(), ..Config::default() };
    cfg.add_program(&excluded_s);
    cfg.select(Some(&excluded_s));
    cfg.save(&cfg_path).unwrap();
    let _ = std::fs::remove_file(cfg_path.with_file_name("ausieve.log"));

    let a = start_tone(&excluded, F_EXCLUDED, &["--duration", "15000"]);
    let _b = start_tone(&tone_exe(), F_KEPT, &["--duration", "15000"]);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_Ausieve"));
    cmd.env("AUSIEVE_CONFIG", &cfg_path);
    let mut tray = Proc::spawn_cmd(cmd);
    let deadline = Instant::now() + Duration::from_secs(5);
    let h = loop {
        if let Some(h) = tray_win::find() {
            break h;
        }
        assert!(Instant::now() < deadline, "tray window never appeared (exit: {:?})", tray.child.try_wait());
        thread::sleep(Duration::from_millis(50));
    };
    thread::sleep(Duration::from_millis(1000));
    assert_excluded("t8 restored from config");
    tray_win::open_and_cancel_menu(h);
    assert!(tray.child.try_wait().unwrap().is_none(), "tray exited while building/showing its menu");

    tray_win::command(h, tray_win::ID_NONE);
    assert_eq!(wait_config(&cfg_path, None).selected, None, "selection not saved");
    thread::sleep(Duration::from_millis(500));
    let (cable, _local) = record_both(1000);
    let (k, x) = levels(&cable.join().unwrap());
    println!("[t8 switched to none] cable: {F_KEPT} Hz {k:.1} dB, {F_EXCLUDED} Hz {x:.1} dB");
    assert!(k > PRESENT_DB && x > PRESENT_DB, "after selecting 'exclude nothing' both tones must pass");

    // an edit made by hand while the tray runs survives the next menu command
    let text = std::fs::read_to_string(&cfg_path).unwrap();
    std::fs::write(&cfg_path, format!("buffer_ms = 25\n{text}")).unwrap();
    tray_win::command(h, tray_win::ID_PROGRAM);
    let c = wait_config(&cfg_path, Some(&excluded_s));
    assert_eq!(c.selected.as_deref(), Some(excluded_s.as_str()), "selection not saved");
    assert_eq!(c.buffer_ms, Some(25), "hand edit lost");
    thread::sleep(Duration::from_millis(500));
    assert_excluded("t8 switched back");

    tray_win::close(h);
    let t = Instant::now();
    while tray.child.try_wait().unwrap().is_none() && t.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(tray.child.try_wait().unwrap().is_some(), "tray did not exit on WM_CLOSE");
    let log = std::fs::read_to_string(cfg_path.with_file_name("ausieve.log")).unwrap();
    println!("[t8] log:\n{log}");
    let excluding = format!("excluding {excluded_s} (pid {})", a.pid());
    for want in [excluding.as_str(), "excluding nothing", "buffer 25 ms", "exit"] {
        assert!(log.contains(want), "{want:?} not in the log");
    }
    drop(a);
}

fn next_output_event(rx: &Receiver<Event>, timeout: Duration) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(Event::Output(r)) => return r,
            Ok(_) => {}
            Err(_) => panic!("no output event within {timeout:?}"),
        }
    }
}

/// 9. Output errors don't end the engine: a missing device and a device held
/// exclusively by another program are reported, and the engine recovers by itself once
/// the device is free (this is what the tray turns into notifications).
#[test]
fn t9_engine_retries_output() {
    let _g = serial();
    let (tx, rx) = mpsc::channel();
    // Not Target::None: that excludes the engine's own process tree, which here is the
    // test process and therefore includes the tone helpers.
    let dummy = start_dummy();
    let engine = Engine::start(Target::Pid(dummy.pid()), "No Such Output Device 1234".into(), move |e| {
        let _ = tx.send(e);
    });
    let e1 = next_output_event(&rx, Duration::from_secs(3)).unwrap_err();
    println!("[t9] missing device -> {e1}");

    let blocker = start_capture(&[]); // another process holds the cable exclusively
    engine.set_output(cable_name());
    let e2 = next_output_event(&rx, Duration::from_secs(3)).unwrap_err();
    println!("[t9] device busy -> {e2}");
    assert!(e2.contains("in use"), "expected an 'in use' error, got {e2}");

    let freed = Instant::now();
    drop(blocker);
    let ok = next_output_event(&rx, Duration::from_secs(6)).expect("engine did not recover");
    println!("[t9] recovered {:?} after the device was freed: {ok}", freed.elapsed());
    thread::sleep(Duration::from_millis(300));
    let _b = start_tone(&tone_exe(), F_KEPT, &["--duration", "3000"]);
    thread::sleep(Duration::from_millis(200));
    let (cable, _local) = record_both(800);
    let (k, _) = levels(&cable.join().unwrap());
    println!("[t9] audio after recovery: {F_KEPT} Hz {k:.1} dB");
    assert!(k > PRESENT_DB, "no audio after recovery");
    drop(engine);
}

/// 10. No clicks/dropouts in the first seconds after capture starts (and afterwards):
/// a continuous 1000 Hz sine plays, capture starts while the cable is being recorded,
/// and the cable waveform is checked sample by sample for discontinuities.
///
/// Reference: Windows' process loopback itself delivers a tiny step whenever any
/// process on the system opens or closes an audio stream (see
/// diag_loopback_vs_other_streams in tests/diag.rs). Such steps are recorded by a second, raw process-loopback recorder; a cable
/// glitch only counts against us if the raw loopback has no step 0..60 ms before it.
#[test]
fn t10_no_glitches_after_start() {
    let _g = serial();
    for attempt in 1..=3 {
        let dummy = start_dummy();
        let _t = start_tone(&tone_exe(), F_EXCLUDED, &["--duration", "9000"]);
        thread::sleep(Duration::from_millis(300));
        let cable = record(Source::Cable, 6000);
        let raw = record(Source::ProcessLoopback(dummy.pid()), 6000);
        thread::sleep(Duration::from_millis(300));
        let pid = dummy.pid().to_string();
        let cap = start_capture(&["--exclude-pid", &pid]);
        let (cable, raw) = (cable.join().unwrap(), raw.join().unwrap());
        drop(cap);
        if cable.gaps > 0 || raw.gaps > 0 {
            println!("[t10] attempt {attempt}: a recorder had gaps (system hiccup); measurement discarded");
            continue;
        }

        // threshold: 5% of the sine amplitude (0.1); a dropped or repeated sample of a
        // 1 kHz sine gives a residual of up to ~2x the amplitude
        let thresh = 0.005;
        let cable_al = align_to(&cable, &raw); // both on the raw recording's timeline
        let onset = cable_al.iter().position(|v| v.abs() > 0.01).expect("sine never reached the cable");
        let onset_ms = onset as f32 * 1000.0 / RATE;
        let raw_onset = raw.samples.iter().position(|v| v.abs() > 0.01).unwrap_or(0);
        let (rg, rfloor) = sine_glitches(&raw.samples[raw_onset..], F_EXCLUDED, thresh);
        let rg: Vec<f32> = rg.iter().map(|t| t + raw_onset as f32 * 1000.0 / RATE).filter(|&t| t > raw_onset as f32 * 1000.0 / RATE + 2.0).collect();
        let (cg, cfloor) = sine_glitches(&cable_al[onset..], F_EXCLUDED, thresh);
        // the first sample after onset is a hard start (silence -> running sine, faded in)
        let cg: Vec<f32> = cg.iter().filter(|&&t| t > 2.0).map(|t| t + onset_ms).collect();
        let ours: Vec<f32> = cg.iter().cloned().filter(|&t| !rg.iter().any(|&r| r <= t + 5.0 && r >= t - 60.0)).collect();
        let early = ours.iter().filter(|&&t| t < onset_ms + 3000.0).count();
        let report = format!(
            "[t10 glitches] raw process loopback (reference): {} steps {:?}, floor {rfloor:.1} dB, top residuals {} | cable: onset at {onset_ms:.0} ms, {} events {:?}, floor {cfloor:.1} dB, top residuals {} | not explained by the reference: {} ({} in the first 3 s) | times relative to qpc {:.1} ms",
            rg.len(),
            &rg[..rg.len().min(8)],
            top_residuals(&raw.samples[raw_onset + 96..], F_EXCLUDED, (raw_onset + 96) as f32 * 1000.0 / RATE),
            cg.len(),
            &cg[..cg.len().min(8)],
            top_residuals(&cable_al[onset + 96..], F_EXCLUDED, (onset + 96) as f32 * 1000.0 / RATE),
            ours.len(),
            early,
            raw.start_qpc as f64 / 1e4
        );
        println!("{report}");
        assert!(ours.is_empty(), "{} glitches introduced by capture after it started: {:?}\n{report}", ours.len(), &ours[..ours.len().min(20)]);
        return;
    }
    panic!("no valid measurement in 3 attempts (recorders kept having gaps)");
}

/// 11. Silence -> sound, like the volume-preview "ding": capture has been running while
/// nothing played for 5 s (process loopback idles and delivers no packets), then a
/// sine starts. The cable must carry it without glitches from the first sample on.
#[test]
fn t11_sound_after_silence() {
    let _g = serial();
    let dummy = start_dummy();
    let pid = dummy.pid().to_string();
    let _cap = start_capture(&["--exclude-pid", &pid]);
    for attempt in 1..=3 {
        thread::sleep(Duration::from_secs(5)); // nothing plays: loopback goes idle
        let cable = record(Source::Cable, 2500);
        let raw = record(Source::ProcessLoopback(dummy.pid()), 2500);
        thread::sleep(Duration::from_millis(200));
        let _t = start_tone(&tone_exe(), F_EXCLUDED, &["--duration", "1800"]);
        let (cable, raw) = (cable.join().unwrap(), raw.join().unwrap());
        if cable.gaps > 0 {
            println!("[t11] attempt {attempt}: cable recorder had gaps; measurement discarded");
            continue;
        }
        let (ours, report) = unexplained_glitches(&cable, &raw, F_EXCLUDED);
        println!("[t11 silence -> sound] {report}");
        assert!(ours.is_empty(), "{} glitches in the cable after silence -> sound: {ours:?}\n{report}", ours.len());
        return;
    }
    panic!("no valid measurement in 3 attempts");
}

/// 12. Silence dither (`--silence-dither`): while nothing plays, the cable must never
/// carry exact digital zeros (receivers such as RustDesk's encoder pause after a run of
/// all-zero frames), yet stay inaudible (< -80 dBFS); real audio still passes cleanly.
/// Without the switch the cable stays at exact zeros (unchanged default behaviour).
#[test]
fn t12_silence_dither() {
    let _g = serial();
    let dummy = start_dummy();
    let pid = dummy.pid().to_string();
    for dither in [false, true] {
        let mut args = vec!["--exclude-pid", pid.as_str()];
        if dither {
            args.push("--silence-dither");
        }
        let cap = start_capture(&args);
        thread::sleep(Duration::from_secs(1)); // nothing plays
        // a recorder-side gap would insert zeros of its own: measure again (up to 3 times)
        let rec = (1..=3)
            .map(|_| record(Source::Cable, 2000).join().unwrap())
            .find(|r| r.gaps == 0)
            .expect("cable recorder had gaps in 3 attempts");
        let s = &rec.samples[RATE as usize / 10..]; // skip the recorder's start-up
        let blocks: Vec<&[f32]> = s.chunks_exact(RATE as usize / 100).collect();
        let zero_samples = s.iter().filter(|v| **v == 0.0).count();
        let all_zero_blocks = blocks.iter().filter(|b| b.iter().all(|v| *v == 0.0)).count();
        let rms = ausieve::dsp::rms_db(s);
        let peak = s.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        println!(
            "[t12 dither {}] {} samples: {zero_samples} exact zeros, {all_zero_blocks}/{} all-zero 10 ms blocks, rms {rms:.1} dBFS, peak {:.1} dBFS",
            if dither { "on" } else { "off" },
            s.len(),
            blocks.len(),
            ausieve::dsp::to_db(peak)
        );
        if dither {
            assert_eq!(all_zero_blocks, 0, "no 10 ms block may be all zeros");
            assert_eq!(zero_samples, 0, "no sample may be an exact zero");
            assert!(rms < -80.0 && ausieve::dsp::to_db(peak) < -80.0, "dither must be inaudible: rms {rms:.1}, peak {peak}");
            // and real audio still passes without glitches
            let cable = record(Source::Cable, 2500);
            let raw = record(Source::ProcessLoopback(dummy.pid()), 2500);
            thread::sleep(Duration::from_millis(200));
            let _t = start_tone(&tone_exe(), F_EXCLUDED, &["--duration", "1800"]);
            let (cable, raw) = (cable.join().unwrap(), raw.join().unwrap());
            let (ours, report) = unexplained_glitches(&cable, &raw, F_EXCLUDED);
            println!("[t12 dither on, tone] {report}");
            assert!(ours.is_empty(), "glitches with dither on: {ours:?}\n{report}");
        } else {
            assert_eq!(zero_samples, s.len(), "without the switch silence stays exact zeros");
        }
        drop(cap);
        thread::sleep(Duration::from_millis(300));
    }
}

/// One run of the "rapid volume clicks" scenario through capture: a continuous 1000 Hz
/// sine plays while another stream opens and closes 20 times, every 150 ms. Returns
/// (cable glitch times in ms, holes in the raw process loopback, report), or None if
/// the cable recorder had gaps.
fn rapid_clicks_through_capture(env: &[(&str, &str)]) -> Option<(Vec<f32>, usize, String)> {
    let dummy = start_dummy();
    let pid = dummy.pid().to_string();
    let _t = start_tone(&tone_exe(), F_EXCLUDED, &["--duration", "9000"]);
    let _cap = start_capture_env(&["--exclude-pid", &pid], env);
    thread::sleep(Duration::from_millis(1000));
    let cable = record(Source::Cable, 5000);
    let cable2 = record(Source::Cable, 5000);
    let raw = record_packets(Source::ProcessLoopback(dummy.pid()), 5000);
    thread::sleep(Duration::from_millis(700));
    rapid_streams(20, 150, false);
    let (cable, cable2, raw) = (cable.join().unwrap(), cable2.join().unwrap(), raw.join().unwrap());
    {
        let skip = RATE as usize / 10;
        let al = align_to(&cable2, &cable);
        let (e1, _) = sine_glitches(&cable.samples[skip..], F_EXCLUDED, 0.005);
        let (e2, _) = sine_glitches(&al[skip.min(al.len())..], F_EXCLUDED, 0.005);
        println!("   [two cable recorders] first: {e1:?} second (same timeline): {e2:?}");
    }
    if cable.gaps > 0 {
        return None;
    }
    let holes = raw.timestamp_gaps().len();
    let skip = RATE as usize / 10;
    let (ev, floor) = sine_glitches(&cable.samples[skip..], F_EXCLUDED, 0.005);
    let ev: Vec<f32> = ev.iter().map(|t| t + 100.0).collect();
    for &t in ev.iter().take(2) {
        let i = (t * RATE / 1000.0) as usize;
        let w: Vec<String> = cable.samples[i.saturating_sub(8)..(i + 8).min(cable.samples.len())].iter().map(|v| format!("{v:.4}")).collect();
        println!("   cable around {t:.1} ms: {}", w.join(" "));
    }
    let report = format!(
        "raw process loopback: {holes} holes ({} waveform jumps) | cable: {} glitches {:?}, floor {floor:.1} dB, top residuals {} | cable times relative to qpc {:.1} ms",
        sine_glitches(&raw.samples[skip..], F_EXCLUDED, 0.005).0.len(),
        ev.len(),
        &ev[..ev.len().min(8)],
        top_residuals(&cable.samples[skip..], F_EXCLUDED, 100.0),
        cable.start_qpc as f64 / 1e4
    );
    Some((ev, holes, report))
}

/// 13. Rapid clicks on the volume slider (each plays a new ding): another stream opens
/// and closes 20 times while a continuous sine plays. Each time, Windows' process
/// loopback loses ~40 ms (unrecoverable: capture inserts silence on the timeline), but
/// the cable must not carry a single hard step (sine-predictor residual above the
/// t10/t11 threshold): the edges of the lost audio are faded.
#[test]
fn t13_rapid_stream_open_close() {
    let _g = serial();
    let (ev, holes, report) = (1..=3).find_map(|_| rapid_clicks_through_capture(&[])).expect("cable recorder kept having gaps");
    println!("[t13] {report}");
    assert!(ev.is_empty(), "[t13] {} discontinuities in the cable ({holes} holes in raw process loopback): {ev:?}
{report}", ev.len());
}
