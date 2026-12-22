//! The tray app's log file: one line per event, written by its own thread so that a slow
//! disk never holds up the caller.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::thread::JoinHandle;

use windows::Win32::System::SystemInformation::GetLocalTime;

/// At this size the file becomes `<name>.old` (replacing the previous one).
const MAX_BYTES: u64 = 512 * 1024;

pub struct Log {
    tx: Option<SyncSender<String>>,
    thread: Option<JoinHandle<()>>,
}

impl Log {
    /// Appends to `path`. If the file can't be written, lines are lost silently.
    pub fn open(path: PathBuf) -> Log {
        let (tx, rx) = mpsc::sync_channel::<String>(256);
        let thread = std::thread::spawn(move || {
            for line in rx {
                let _ = append(&path, &line, MAX_BYTES);
            }
        });
        Log { tx: Some(tx), thread: Some(thread) }
    }

    /// Never blocks: the line is dropped if the writer is far behind.
    pub fn line(&self, text: &str) {
        let t = unsafe { GetLocalTime() };
        let line = format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} {}\n",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds,
            text.replace(['\r', '\n'], " ")
        );
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(line);
        }
    }
}

impl Drop for Log {
    /// Writes what is still queued.
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Events are rare, so the file is opened for each line: it can be deleted at any time.
fn append(path: &Path, line: &str, max: u64) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() >= max) {
        std::fs::rename(path, path.with_extension("log.old"))?;
    }
    let mut f: File = OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_lines_and_limits_the_size() {
        let dir = std::env::temp_dir().join(format!("ausieve-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("ausieve.log");
        let log = Log::open(p.clone());
        log.line("first");
        log.line("two\nlines");
        drop(log);
        let text = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.len() == 2 && lines[0].ends_with(" first") && lines[1].ends_with(" two lines"), "{text}");

        append(&p, "new\n", 10).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new\n");
        assert_eq!(std::fs::read_to_string(dir.join("ausieve.log.old")).unwrap(), text);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
