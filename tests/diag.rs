//! One-off diagnostics on real audio devices, all ignored by default. They print
//! measurements and assert almost nothing. Run one with
//! `cargo test --test diag <name> -- --ignored --nocapture`.

mod common;

use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use ausieve::wasapi::{self, CaptureStream, CHANNELS, SAMPLE_RATE};
use common::*;

/// Glitches at the start of (a) a tone played straight into the
/// cable, recorded from the cable, and (b) raw process-loopback capture.
#[test]
#[ignore]
fn diag_glitch_sources() {
    let _g = serial();
    // (a) VAC + recorder alone
    let cable = record(Source::Cable, 4000);
    thread::sleep(Duration::from_millis(300));
    let c = cable_name();
    let _t = start_tone(&tone_exe(), F_EXCLUDED, &["--device", &c, "--duration", "3500"]);
    let rec = cable.join().unwrap();
    let onset = rec.samples.iter().position(|v| v.abs() > 0.01).unwrap_or(0);
    let (ev, floor) = sine_glitches(&rec.samples[onset..], F_EXCLUDED, 0.005);
    println!("[diag a: tone -> cable directly] {} events {:?} floor {floor:.1} dB", ev.len(), &ev[..ev.len().min(10)]);
    drop(_t);
    thread::sleep(Duration::from_millis(300));

    // (b) raw process loopback (exclude a dummy), tone on the default device
    let dummy = start_dummy();
    let _t = start_tone(&tone_exe(), F_EXCLUDED, &["--duration", "5000"]);
    thread::sleep(Duration::from_millis(300));
    wasapi::init_com().unwrap();
    let mut cap = CaptureStream::process_loopback(dummy.pid(), false, raw_buffer_ms(), SAMPLE_RATE).unwrap();
    let mut samples = Vec::new();
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(4000) {
        cap.wait(Duration::from_millis(50));
        cap.read(|p| samples.extend(p.samples.chunks(CHANNELS).map(|f| f[0]))).unwrap();
    }
    let onset = samples.iter().position(|v| v.abs() > 0.01).unwrap_or(0);
    let (ev, floor) = sine_glitches(&samples[onset..], F_EXCLUDED, 0.005);
    println!("[diag b: raw process loopback] onset {onset} {} events {:?} floor {floor:.1} dB", ev.len(), &ev[..ev.len().min(10)]);
}

/// A synthetic sine pushed straight into our exclusive Output
/// (no process loopback), recorded from the cable. Periods via AUSIEVE_PERIOD_MS.
#[test]
#[ignore]
fn diag_exclusive_output_alone() {
    let _g = serial();
    let cable = record(Source::Cable, 4500);
    thread::sleep(Duration::from_millis(300));
    let out = ausieve::output::Output::open(&cable_name(), 15).unwrap();
    let w = 2.0 * std::f64::consts::PI * F_EXCLUDED as f64 / out.rate as f64;
    let mut n: u64 = 0;
    let t0 = Instant::now();
    // push 10 ms packets on a 10 ms schedule, like process loopback does
    while t0.elapsed() < Duration::from_millis(4000) {
        let due = (t0.elapsed().as_secs_f64() * out.rate as f64) as u64;
        while n + 480 <= due + 480 {
            let mut pkt = Vec::with_capacity(480 * CHANNELS);
            for i in 0..480u64 {
                let v = (0.1 * (w * (n + i) as f64).sin()) as f32;
                pkt.extend([v, v]);
            }
            out.push(&pkt);
            n += 480;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let rec = cable.join().unwrap();
    let onset = rec.samples.iter().position(|v| v.abs() > 0.01).unwrap_or(0);
    let (ev, floor) = sine_glitches(&rec.samples[onset..], F_EXCLUDED, 0.005);
    println!("[diag exclusive alone] {} | {} events {:?} floor {floor:.1} dB | {:?}", out.description, ev.len(), &ev[..ev.len().min(12)], out.stats());
}

/// Does another stream starting/stopping on the system disturb raw
/// process loopback (no part of our output involved)?
#[test]
#[ignore]
fn diag_loopback_vs_other_streams() {
    let _g = serial();
    let dummy = start_dummy();
    let _t = start_tone(&tone_exe(), F_EXCLUDED, &["--duration", "6000"]);
    thread::sleep(Duration::from_millis(300));
    wasapi::init_com().unwrap();
    let mut cap = CaptureStream::process_loopback(dummy.pid(), false, raw_buffer_ms(), SAMPLE_RATE).unwrap();
    let mut samples = Vec::new();
    let t = Instant::now();
    let mut other: Option<Proc> = None;
    let mut marks = Vec::new();
    while t.elapsed() < Duration::from_millis(5000) {
        let ms = t.elapsed().as_millis();
        if ms > 1000 && other.is_none() && marks.is_empty() {
            marks.push(("start", ms));
            // a silent stream (freq 0) opened by another process
            other = Some(start_tone(&tone_exe(), 0.0, &["--duration", "1500"]));
        }
        if ms > 3500 && marks.len() == 1 {
            marks.push(("ended by now", ms));
            other = None;
        }
        cap.wait(Duration::from_millis(50));
        cap.read(|p| samples.extend(p.samples.chunks(CHANNELS).map(|f| f[0]))).unwrap();
    }
    let onset = samples.iter().position(|v| v.abs() > 0.01).unwrap_or(0);
    let (ev, floor) = sine_glitches(&samples[onset..], F_EXCLUDED, 0.005);
    println!("[diag c: loopback while another stream starts/stops] marks {marks:?} | {} events {:?} floor {floor:.1} dB", ev.len(), &ev[..ev.len().min(10)]);
    drop(other);
}

/// Does opening a capture device make some other program (e.g. an
/// antivirus microphone alert) play a sound? No test tone plays; the raw process
/// loopback is watched while the cable's recording side is opened at ~1 s by this
/// process and at ~3 s by a fresh child process.
#[test]
#[ignore]
fn diag_sound_on_capture_open() {
    let _g = serial();
    let dummy = start_dummy();
    let raw = record(Source::ProcessLoopback(dummy.pid()), 6000);
    let local = record(Source::Local, 6000);
    thread::sleep(Duration::from_millis(1000));
    let c1 = record(Source::Cable, 500);
    thread::sleep(Duration::from_millis(2000));
    // a new process opening a capture device: capture.exe itself only opens loopback, so
    // use a second copy of this test binary? Simpler: capture.exe (process loopback).
    let pid = dummy.pid().to_string();
    let cap = start_capture(&["--exclude-pid", &pid]);
    let (raw, local) = (raw.join().unwrap(), local.join().unwrap());
    drop(c1.join());
    drop(cap);
    let env = |r: &Recording| -> String {
        r.samples.chunks(RATE as usize / 10).map(|c| format!("{:.0}", ausieve::dsp::rms_db(c))).collect::<Vec<_>>().join(" ")
    };
    println!("[diag alert] raw loopback 100 ms RMS: {}", env(&raw));
    println!("[diag alert] local output 100 ms RMS: {}", env(&local));
}

/// The real volume-preview "ding" (the `.Default` system sound,
/// `AUSIEVE_DING` or `C:\Windows\Media\Windows Background.wav`) after 5 s of
/// silence. Records the cable and the raw process loopback, aligns them sample-exactly
/// and reports peaks, clipped samples, the cable-minus-reference residual, and whether
/// the cable carries exact digital zeros while nothing plays.
#[test]
#[ignore]
fn diag_ding() {
    let _g = serial();
    let wav = std::env::var("AUSIEVE_DING").unwrap_or_else(|_| r"C:\Windows\Media\Windows Background.wav".into());
    let dummy = start_dummy();
    let pid = dummy.pid().to_string();
    // AUSIEVE_USE_RUNNING=1: measure an already running capture/tray instead
    let cap = std::env::var_os("AUSIEVE_USE_RUNNING").is_none().then(|| start_capture(&["--exclude-pid", &pid]));
    for round in 1..=3 {
        thread::sleep(Duration::from_secs(5));
        let cable = record(Source::Cable, 4500);
        let raw = record(Source::ProcessLoopback(dummy.pid()), 4500);
        thread::sleep(Duration::from_millis(1000));
        let mut ps = Command::new("powershell");
        ps.args(["-NoProfile", "-Command", &format!("(New-Object Media.SoundPlayer '{wav}').PlaySync()")]);
        let st = ps.status().unwrap();
        assert!(st.success());
        let (cable, raw) = (cable.join().unwrap(), raw.join().unwrap());
        let cable_al = align_to(&cable, &raw);
        // silence before the ding: exact zeros?
        let pre = &cable_al[..(RATE as usize * 8 / 10).min(cable_al.len())];
        let pre_nonzero = pre.iter().filter(|v| **v != 0.0).count();
        let pre_max = pre.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let peak = |x: &[f32]| x.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let clipped = |x: &[f32]| x.iter().filter(|v| v.abs() >= 0.9999).count();
        // refine alignment by cross-correlation around the ding
        let Some(r_on) = raw.samples.iter().position(|v| v.abs() > 0.001) else {
            println!("[diag ding {round}] ding not in process loopback");
            continue;
        };
        let Some(c_on) = cable_al.iter().position(|v| v.abs() > 0.001) else {
            println!("[diag ding {round}] ding not in cable");
            continue;
        };
        let start = r_on.saturating_sub(480);
        let n = (RATE as usize * 2).min(raw.samples.len() - start);
        let reference = &raw.samples[start..start + n];
        let delayed = &cable_al[start..(start + n + 9600).min(cable_al.len())];
        let (lag, corr) = xcorr_lag(reference, delayed, 4800);
        let m = n.min(delayed.len() - lag);
        let (num, den) = (0..m).fold((0.0f64, 0.0f64), |(a, b), i| (a + (delayed[i + lag] * reference[i]) as f64, b + (reference[i] * reference[i]) as f64));
        let gain = (num / den) as f32;
        let res: Vec<f32> = (0..m).map(|i| delayed[i + lag] - gain * reference[i]).collect();
        let sig_rms = ausieve::dsp::rms_db(&reference[..m]);
        let res_rms = ausieve::dsp::rms_db(&res);
        let res_peak = peak(&res);
        // where is the residual largest (10 ms blocks above -60 dB)
        let bad: Vec<String> = res
            .chunks(480)
            .enumerate()
            .filter(|(_, c)| ausieve::dsp::rms_db(c) > -60.0)
            .map(|(i, c)| format!("{}ms:{:.0}", i * 10, ausieve::dsp::rms_db(c)))
            .take(12)
            .collect();
        println!(
            "[diag ding {round}] silence before: {pre_nonzero} non-zero samples (max {pre_max:e}) | raw peak {:.4} ({:.1} dBFS), clipped {} | cable peak {:.4}, clipped {} | lag {:.2} ms (cable after raw {:.1} ms), corr {corr:.5}, gain {gain:.4} | signal {sig_rms:.1} dB, residual {res_rms:.1} dB (peak {res_peak:.4}), loud residual blocks {bad:?} | recorder gaps cable {} raw {}",
            peak(&raw.samples),
            ausieve::dsp::to_db(peak(&raw.samples)),
            clipped(&raw.samples),
            peak(&cable_al),
            clipped(&cable_al),
            lag as f32 * 1000.0 / RATE,
            (c_on as f32 - r_on as f32) * 1000.0 / RATE,
            cable.gaps,
            raw.gaps
        );
    }
    drop(cap);
}

/// A continuous 1000 Hz tone for `AUSIEVE_LONG_MS` (default
/// 20000) ms through capture; counts cable glitches the raw loopback doesn't explain.
/// Run with AUSIEVE_STATS=1 to see capture's per-second underruns.
#[test]
#[ignore]
fn diag_long_run() {
    let _g = serial();
    let ms: u64 = std::env::var("AUSIEVE_LONG_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(20000);
    let dummy = start_dummy();
    let pid = dummy.pid().to_string();
    let _cap = start_capture(&["--exclude-pid", &pid]);
    let dur = (ms + 3000).to_string();
    let _t = start_tone(&tone_exe(), F_EXCLUDED, &["--duration", &dur]);
    thread::sleep(Duration::from_millis(500));
    let cable = record(Source::Cable, ms);
    let raw = record(Source::ProcessLoopback(dummy.pid()), ms);
    // AUSIEVE_INJECT=1: every 1.5 s another process opens a (silent) stream for 0.5 s
    let mut opened = Vec::new();
    if std::env::var_os("AUSIEVE_INJECT").is_some() {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(ms.saturating_sub(1500)) {
            thread::sleep(Duration::from_millis(1000));
            opened.push(t0.elapsed().as_millis());
            let _o = start_tone(&tone_exe(), 0.0, &["--duration", "500"]);
            thread::sleep(Duration::from_millis(500));
        }
    }
    let (cable, raw) = (cable.join().unwrap(), raw.join().unwrap());
    let (ours, report) = unexplained_glitches(&cable, &raw, F_EXCLUDED);
    println!("[diag long run] other streams opened at {opened:?} ms");
    println!("[diag long run {ms} ms] recorder gaps cable {} raw {} | {report}", cable.gaps, raw.gaps);
    println!("[diag long run] unexplained glitches: {} = {:.1} per minute, at {:?}", ours.len(), ours.len() as f64 * 60000.0 / ms as f64, ours);
}

/// Per-packet log of raw process loopback while another process
/// opens and closes a stream: arrival time, QPC timestamp, frames, flags. Shows whether
/// such events lose audio (timestamp jumps) or only delay delivery.
#[test]
#[ignore]
fn diag_packets_on_stream_open() {
    let _g = serial();
    let dummy = start_dummy();
    let _t = start_tone(&tone_exe(), F_EXCLUDED, &["--duration", "6000"]);
    thread::sleep(Duration::from_millis(300));
    wasapi::init_com().unwrap();
    let mut cap = CaptureStream::process_loopback(dummy.pid(), false, raw_buffer_ms(), SAMPLE_RATE).unwrap();
    let t0 = Instant::now();
    let mut log: Vec<(f64, u64, usize, u32)> = Vec::new();
    let mut samples: Vec<f32> = Vec::new();
    let mut other: Option<Proc> = None;
    let mut marks = Vec::new();
    while t0.elapsed() < Duration::from_millis(3000) {
        let ms = t0.elapsed().as_millis();
        if ms > 1000 && marks.is_empty() {
            marks.push(("open", ms));
            other = Some(start_tone(&tone_exe(), 0.0, &["--duration", "800"]));
        }
        if ms > 2200 && marks.len() == 1 {
            marks.push(("closed by", ms));
            other = None;
        }
        cap.wait(Duration::from_millis(50));
        cap.read(|p| {
            log.push((t0.elapsed().as_secs_f64() * 1000.0, p.qpc_100ns, p.samples.len() / CHANNELS, p.flags));
            samples.extend(p.samples.chunks(CHANNELS).map(|f| f[0]));
        })
        .unwrap();
    }
    drop(other);
    println!("[diag packets] marks {marks:?}");
    let q0 = log[0].1;
    let mut frames_total = 0usize;
    for (i, (at, q, n, fl)) in log.iter().enumerate() {
        let dq = if i > 0 { (*q as f64 - log[i - 1].1 as f64) / 1e4 } else { 0.0 };
        let da = if i > 0 { at - log[i - 1].0 } else { 0.0 };
        let qms = (*q - q0) as f64 / 1e4;
        // data position vs timestamp: drift > 0 means the timestamp ran ahead of the data
        let drift = qms - frames_total as f64 * 1000.0 / RATE as f64;
        if dq > 10.5 || dq < 9.5 || da > 13.0 || *fl != 0 || drift.abs() > 1.0 {
            println!("  #{i} arrive {at:.1} (+{da:.1}) qpc +{qms:.1} (+{dq:.1}) frames {n} flags {fl:#x} ts-minus-data {drift:.1} ms");
        }
        frames_total += n;
    }
    let (ev, floor) = sine_glitches(&samples[RATE as usize / 100..], F_EXCLUDED, 0.005);
    println!("[diag packets] {} packets, data {:.1} ms vs timestamps {:.1} ms; contiguous-data glitches {} {:?} (floor {floor:.1} dB), top {}", log.len(), frames_total as f64 * 1000.0 / RATE as f64, (log.last().unwrap().1 - q0) as f64 / 1e4 + 10.0, ev.len(), ev, top_residuals(&samples[RATE as usize / 100..], F_EXCLUDED, 10.0));
}

/// A continuous 1000 Hz sine plays; another stream is opened and
/// closed 20 times in a row (`AUSIEVE_EVERY_MS`, default 150). Raw process
/// loopback and device loopback of the tone device are recorded at the same time; for
/// each: timestamp gaps (lost audio), DATA_DISCONTINUITY flags, and waveform jumps.
#[test]
#[ignore]
fn diag_rapid_streams() {
    let _g = serial();
    let every: u64 = std::env::var("AUSIEVE_EVERY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(150);
    let dummy = start_dummy();
    let _t = start_tone(&tone_exe(), F_EXCLUDED, &["--duration", "12000"]);
    thread::sleep(Duration::from_millis(500));
    let ms = 20 * every + 2000;
    let raw = record_packets(Source::ProcessLoopback(dummy.pid()), ms);
    let dev = record_packets(Source::Local, ms);
    thread::sleep(Duration::from_millis(700));
    let opened = rapid_streams(20, every, std::env::var_os("AUSIEVE_BEEP").is_some());
    let (raw, dev) = (raw.join().unwrap(), dev.join().unwrap());
    println!("[diag rapid] streams opened every {every} ms at qpc {:.0}..{:.0} ms", opened[0], opened[opened.len() - 1]);
    for (name, r) in [("process loopback", &raw), ("device loopback", &dev)] {
        let skip = RATE as usize / 10;
        let (ev, floor) = sine_glitches(&r.samples[skip..], F_EXCLUDED, 0.005);
        let gaps = r.timestamp_gaps();
        let jumps_at_gaps = gaps.iter().filter(|(p, _, _)| ev.iter().any(|&t| ((t * RATE / 1000.0) as isize + skip as isize - *p as isize).abs() < 48)).count();
        println!(
            "[diag rapid] {name}: {} packets, {} DATA_DISCONTINUITY flags, {} timestamp gaps (missing ms {:?}), {} waveform jumps (floor {floor:.1} dB), {jumps_at_gaps} of the gaps have a jump within 1 ms",
            r.log.len(),
            r.flagged(),
            gaps.len(),
            gaps.iter().map(|g| (g.2 * 10.0).round() / 10.0).collect::<Vec<_>>(),
            ev.len(),
        );
        println!("[diag rapid] {name} top residuals {}", top_residuals(&r.samples[skip..], F_EXCLUDED, 0.0));
        let (ev, _) = sine_glitches(&r.samples[skip..], F_EXCLUDED, 0.005);
        let pos: Vec<f32> = gaps.iter().map(|g| g.0 as f32 * 1000.0 / RATE).collect();
        println!("[diag rapid] {name} jumps at {:?}
   gaps at {:?}", &ev[..ev.len().min(12)].iter().map(|t| t + 100.0).collect::<Vec<_>>(), &pos[..pos.len().min(6)]);
    }
    // the raw packets through the timeline logic (offline), like the engine does
    let mut tl = ausieve::timeline::Timeline::new(SAMPLE_RATE);
    let mut out: Vec<f32> = Vec::new();
    let mut i = 0;
    for &(q, n, _) in &raw.log {
        let pkt: Vec<f32> = raw.samples[i..i + n].iter().flat_map(|v| [*v; CHANNELS]).collect();
        let (hole, s) = tl.packet(&pkt, q);
        let mut tail: Vec<f32> = out[out.len().saturating_sub(hole.fade_out)..].iter().flat_map(|v| [*v; CHANNELS]).collect();
        ausieve::timeline::fade_out_tail(&mut tail, hole.fade_out);
        let at = out.len() - tail.len() / CHANNELS;
        out.truncate(at);
        out.extend(tail.chunks(CHANNELS).map(|f| f[0]));
        out.extend(std::iter::repeat_n(0.0, hole.frames));
        out.extend(s.chunks(CHANNELS).map(|f| f[0]));
        i += n;
    }
    let (ev, floor) = sine_glitches(&out[RATE as usize / 10..], F_EXCLUDED, 0.005);
    println!("[diag rapid] timeline offline: {} holes, {} cuts faded, {} hard steps left {:?} (floor {floor:.1} dB), top residuals {}", tl.holes, tl.cuts, ev.len(), &ev[..ev.len().min(8)], top_residuals(&out[RATE as usize / 10..], F_EXCLUDED, 100.0));
    for &t in ev.iter().take(3) {
        let c = ((t + 100.0) * RATE / 1000.0) as usize;
        let w: Vec<String> = out[c.saturating_sub(6)..(c + 6).min(out.len())].iter().map(|v| format!("{v:.4}")).collect();
        println!("   around {:.1} ms: {}", t + 100.0, w.join(" "));
    }
    // packets around the first two holes
    let mut pos = 0usize;
    let g: Vec<usize> = raw.timestamp_gaps().iter().map(|g| g.0).take(2).collect();
    for (k, &(q, n, f)) in raw.log.iter().enumerate() {
        if g.iter().any(|&gp| pos + 1000 >= gp && pos <= gp + 2500) {
            let (pq, pn, _) = if k > 0 { raw.log[k - 1] } else { (q, 0, 0) };
            let step = (q as f64 - pq as f64) / 1e4 - pn as f64 * 1000.0 / RATE as f64;
            // largest residual inside this packet
            let c = 2.0 * (2.0 * std::f32::consts::PI * F_EXCLUDED / RATE).cos();
            let (mut mr, mut at) = (0.0f32, 0usize);
            for j in pos.max(2)..pos + n {
                let r = (raw.samples[j] - c * raw.samples[j - 1] + raw.samples[j - 2]).abs();
                if r > mr { mr = r; at = j - pos; }
            }
            let pk = raw.samples[pos..pos + n].iter().fold(0.0f32, |m, v| m.max(v.abs()));
            let first_nz = raw.samples[pos..pos + n].iter().position(|v| *v != 0.0);
            println!("   pkt #{k} at sample {pos} ({:.1} ms): frames {n} flags {f:#x} ts step beyond prev end {step:+.2} ms | max residual {mr:.4} at +{at} | peak {pk:.4} first nonzero {first_nz:?}", pos as f32 * 1000.0 / RATE);
        }
        pos += n;
    }
}

/// The real thing. A ding (`AUSIEVE_DING`, default
/// Windows Background.wav) restarted 15 times every 150 ms (`SoundPlayer.Play()`, like
/// rapid clicks on the volume slider), through capture.
/// The cable is compared with device loopback (what "System sound" sends). Counts 5 ms
/// dropout blocks (device loopback loud, cable >12 dB quieter) and reports the residual.
#[test]
#[ignore]
fn diag_rapid_dings() {
    let _g = serial();
    let wav = std::env::var("AUSIEVE_DING").unwrap_or_else(|_| r"C:\Windows\Media\Windows Background.wav".into());
    let dummy = start_dummy();
    let pid = dummy.pid().to_string();
    for (label, env) in [("capture", &[][..])] {
        let _cap = start_capture_env(&["--exclude-pid", &pid], env);
        thread::sleep(Duration::from_millis(1500));
        let cable = record(Source::Cable, 6000);
        let local = record(Source::Local, 6000);
        thread::sleep(Duration::from_millis(300));
        let mut ps = Command::new("powershell");
        ps.args(["-NoProfile", "-Command", &format!("$p = New-Object Media.SoundPlayer '{wav}'; $p.Load(); for ($i = 0; $i -lt 15; $i++) {{ $p.Play(); Start-Sleep -Milliseconds 150 }}; Start-Sleep -Milliseconds 1500")]);
        assert!(ps.status().unwrap().success());
        let (cable, local) = (cable.join().unwrap(), local.join().unwrap());
        let cable_al = align_to(&cable, &local);
        let Some(on) = local.samples.iter().position(|v| v.abs() > 0.001) else {
            println!("[diag rapid dings {label}] no ding in device loopback");
            continue;
        };
        let start = on.saturating_sub(480);
        let n = (RATE as usize * 3).min(local.samples.len() - start);
        let reference = &local.samples[start..start + n];
        let delayed = &cable_al[start..(start + n + 9600).min(cable_al.len())];
        let (lag, corr) = xcorr_lag(reference, delayed, 4800);
        let m = n.min(delayed.len() - lag);
        let (num, den) = (0..m).fold((0.0f64, 0.0f64), |(a, b), i| (a + (delayed[i + lag] * reference[i]) as f64, b + (reference[i] * reference[i]) as f64));
        let gain = (num / den) as f32;
        let blk = 240;
        let mut dropouts = Vec::new();
        for (k, (r, c)) in reference[..m].chunks(blk).zip(delayed[lag..lag + m].chunks(blk)).enumerate() {
            let (lr, lc) = (ausieve::dsp::rms_db(r), ausieve::dsp::rms_db(c) - ausieve::dsp::to_db(gain));
            if lr > -40.0 && lc < lr - 12.0 {
                dropouts.push(k * 5);
            }
        }
        let res: Vec<f32> = (0..m).map(|i| delayed[i + lag] - gain * reference[i]).collect();
        println!(
            "[diag rapid dings {label}] lag {:.2} ms, corr {corr:.4}, gain {gain:.3} | signal {:.1} dB, residual {:.1} dB | dropout blocks (5 ms): {} at {:?} | recorder gaps cable {} local {}",
            lag as f32 * 1000.0 / RATE,
            ausieve::dsp::rms_db(&reference[..m]),
            ausieve::dsp::rms_db(&res),
            dropouts.len(),
            &dropouts[..dropouts.len().min(12)],
            cable.gaps,
            local.gaps
        );
    }
}

impl PacketRec {
    /// QPC time (ms) of sample `idx` (from the packet containing it).
    fn qpc_ms_at(&self, idx: usize) -> f64 {
        let mut pos = 0usize;
        for &(q, n, _) in &self.log {
            if idx < pos + n {
                return q as f64 / 1e4 + (idx - pos) as f64 * 1000.0 / RATE as f64;
            }
            pos += n;
        }
        self.log.last().map(|l| l.0 as f64 / 1e4).unwrap_or(0.0)
    }

    /// Runs of exact zeros (at least 1 ms) that start right after non-zero audio:
    /// (qpc ms of the first zero, length ms).
    fn zero_runs(&self) -> Vec<(f64, f64)> {
        let mut out = Vec::new();
        let mut i = 1;
        let x = &self.samples;
        while i < x.len() {
            if x[i] == 0.0 && x[i - 1] != 0.0 {
                let s = i;
                while i < x.len() && x[i] == 0.0 {
                    i += 1;
                }
                if i - s >= RATE as usize / 1000 && i < x.len() {
                    out.push((self.qpc_ms_at(s), (i - s) as f64 * 1000.0 / RATE as f64));
                }
            }
            i += 1;
        }
        out
    }
}

/// ONE ding (`AUSIEVE_DING`, default Windows
/// Background.wav), (a) after silence and (b) while a continuous 1000 Hz sine plays.
/// Locates, on the QPC timeline relative to the ding's start/end in device loopback,
/// where process loopback has timestamp holes and runs of zeros. Then compares the
/// cable (through capture) with device loopback.
#[test]
#[ignore]
fn diag_single_ding() {
    let _g = serial();
    let wav = std::env::var("AUSIEVE_DING").unwrap_or_else(|_| r"C:\Windows\Media\Windows Background.wav".into());
    let dummy = start_dummy();
    let pid = dummy.pid().to_string();
    // AUSIEVE_CASE=sine: only the case over a sine
    let only_sine = std::env::var("AUSIEVE_CASE").is_ok_and(|v| v == "sine");
    for with_sine in [false, true] {
        if only_sine && !with_sine {
            continue;
        }
        for (label, env) in [("capture", &[][..])] {
            let case = format!("{} / {label}", if with_sine { "over a sine" } else { "after silence" });
            let _t = with_sine.then(|| start_tone(&tone_exe(), F_EXCLUDED, &["--duration", "9000"]));
            let _cap = start_capture_env(&["--exclude-pid", &pid], env);
            thread::sleep(Duration::from_millis(if with_sine { 1500 } else { 4000 }));
            let raw = record_packets(Source::ProcessLoopback(dummy.pid()), 4000);
            let dev = record_packets(Source::Local, 4000);
            let cable = record_packets(Source::Cable, 4000);
            thread::sleep(Duration::from_millis(500));
            let mut ps = Command::new("powershell");
            ps.args(["-NoProfile", "-Command", &format!("$p = New-Object Media.SoundPlayer '{wav}'; $p.Load(); $q0 = [Diagnostics.Stopwatch]::GetTimestamp(); $p.PlaySync(); $q1 = [Diagnostics.Stopwatch]::GetTimestamp(); Write-Output \"$q0 $q1 $([Diagnostics.Stopwatch]::Frequency)\"")]);
            let o = ps.output().unwrap();
            let v: Vec<f64> = String::from_utf8_lossy(&o.stdout).split_whitespace().filter_map(|s| s.parse().ok()).collect();
            let (raw, dev, cable) = (raw.join().unwrap(), dev.join().unwrap(), cable.join().unwrap());
            // ding activity in device loopback: where the signal departs from the sine
            // (or from silence)
            let c = 2.0 * (2.0 * std::f32::consts::PI * F_EXCLUDED / RATE).cos();
            let active: Vec<usize> = (2..dev.samples.len())
                .filter(|&n| {
                    let x = &dev.samples;
                    if with_sine { (x[n] - c * x[n - 1] + x[n - 2]).abs() > 0.003 } else { x[n].abs() > 0.0005 }
                })
                .collect();
            let (Some(&a0), Some(&a1)) = (active.first(), active.last()) else {
                // locate the process-loopback holes relative to PlaySync's call/return
                if v.len() == 3 {
                    let (c0, c1) = (v[0] / v[2] * 1000.0, v[1] / v[2] * 1000.0);
                    let holes: Vec<String> = raw.timestamp_gaps().iter().map(|g| format!("call{:+.1} / return{:+.1} ({:.1} ms)", g.1 - c0, g.1 - c1, g.2)).collect();
                    let zeros: Vec<String> = raw.zero_runs().iter().filter(|z| z.1 < 200.0).map(|z| format!("call{:+.1} ({:.1} ms)", z.0 - c0, z.1)).collect();
                    println!("[diag single ding {case}] ding not found in device loopback; PlaySync took {:.0} ms; process loopback holes {holes:?}; zero runs {zeros:?}; device loopback holes {}", c1 - c0, dev.timestamp_gaps().len());
                }
                continue;
            };
            let (on, off) = (dev.qpc_ms_at(a0), dev.qpc_ms_at(a1));
            let rel = |q: f64| {
                if q < on + (off - on) / 2.0 { format!("onset{:+.1}", q - on) } else { format!("end{:+.1}", q - off) }
            };
            let holes: Vec<String> = raw.timestamp_gaps().iter().map(|g| format!("{} ({:.1} ms)", rel(g.1), g.2)).collect();
            let zeros: Vec<String> = raw.zero_runs().iter().filter(|z| z.1 < 200.0).map(|z| format!("{} ({:.1} ms)", rel(z.0), z.1)).collect();
            let first_raw = raw.log.first().map(|l| rel(l.0 as f64 / 1e4)).unwrap_or_default();
            let ps_times = if v.len() == 3 { format!("PlaySync called at {}, returned at {}", rel(v[0] / v[2] * 1000.0), rel(v[1] / v[2] * 1000.0)) } else { String::new() };
            println!("[diag single ding {case}] ding in device loopback {on:.1}..{off:.1} ms qpc ({:.0} ms long); {ps_times}; device loopback holes {}", off - on, dev.timestamp_gaps().len());
            println!("    process loopback: first packet {first_raw}; holes {holes:?}; zero runs after audio {zeros:?}");
            // cable vs device loopback: align by cross-correlation around the ding
            let cq0 = cable.log.first().map(|l| l.0 as f64 / 1e4).unwrap_or(0.0);
            let dq0 = dev.log.first().map(|l| l.0 as f64 / 1e4).unwrap_or(0.0);
            // place both on dev's sample timeline (contiguous; neither recorder had holes)
            let off_s = ((cq0 - dq0) * RATE as f64 / 1000.0).round() as i64;
            let start = a0.saturating_sub(2400);
            let n = (a1 + 2400).min(dev.samples.len()) - start;
            let reference = &dev.samples[start..start + n];
            let cab: Vec<f32> = (0..n + 9600).map(|i| {
                let j = (start + i) as i64 - off_s;
                if j >= 0 && (j as usize) < cable.samples.len() { cable.samples[j as usize] } else { 0.0 }
            }).collect();
            let (lag, corr) = xcorr_lag(reference, &cab, 4800);
            let (num, den) = (0..n).fold((0.0f64, 0.0f64), |(a, b), i| (a + (cab[i + lag] * reference[i]) as f64, b + (reference[i] * reference[i]) as f64));
            let gain = (num / den) as f32;
            let blk = 240;
            let mut dropouts = Vec::new();
            for (k, (r, cc)) in reference.chunks(blk).zip(cab[lag..lag + n].chunks(blk)).enumerate() {
                let (lr, lc) = (ausieve::dsp::rms_db(r), ausieve::dsp::rms_db(cc) - ausieve::dsp::to_db(gain));
                if lr > -45.0 && lc < lr - 10.0 {
                    dropouts.push(rel(dev.qpc_ms_at(start + k * blk)));
                }
            }
            let res: Vec<f32> = (0..n).map(|i| cab[i + lag] - gain * reference[i]).collect();
            let worst: Vec<String> = res.chunks(blk).enumerate()
                .map(|(k, b)| (ausieve::dsp::rms_db(b) - ausieve::dsp::rms_db(&reference[k * blk..(k * blk + blk).min(n)]), k))
                .filter(|(d, _)| *d > -10.0)
                .take(10)
                .map(|(d, k)| format!("{}:{d:+.0}dB", rel(dev.qpc_ms_at(start + k * blk))))
                .collect();
            println!(
                "    cable vs device loopback: lag {:.2} ms, corr {corr:.4}, gain {gain:.3}, residual {:.1} dB rel. signal | 5 ms dropout blocks {} {dropouts:?} | cable recorder holes {:?} | blocks with residual > -10 dB rel. {worst:?}",
                lag as f32 * 1000.0 / RATE,
                ausieve::dsp::rms_db(&res) - ausieve::dsp::rms_db(reference),
                dropouts.len(),
                cable.timestamp_gaps().iter().map(|g| (rel(g.1), (g.2 * 10.0).round() / 10.0)).collect::<Vec<_>>()
            );
            thread::sleep(Duration::from_millis(300));
        }
    }
}
