//! Logging that never blocks request handling.
//!
//! Handlers only format a line and hand it to a bounded queue. A dedicated
//! thread writes the queue to `logs/info.log` and `logs/error.log`, so a slow
//! or stalled disk delays the log files instead of the server. When the queue
//! is full, lines are dropped and the count is reported once the writer
//! catches up.

use chrono::Local;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

const QUEUE_CAPACITY: usize = 20_000;
const INFO_PATH: &str = "logs/info.log";
const ERROR_PATH: &str = "logs/error.log";
const INFO_MAX_BYTES: u64 = 20 * 1024 * 1024;
const ERROR_MAX_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Level {
    Info,
    Error,
}

static QUEUE: OnceLock<SyncSender<(Level, String)>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);

pub fn init() -> io::Result<()> {
    fs::create_dir_all("logs")?;
    archive_oversized(INFO_PATH, INFO_MAX_BYTES)?;
    archive_oversized(ERROR_PATH, ERROR_MAX_BYTES)?;
    let info = RotatingFile::open(INFO_PATH, INFO_MAX_BYTES)?;
    let error = RotatingFile::open(ERROR_PATH, ERROR_MAX_BYTES)?;
    let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
    if QUEUE.set(sender).is_ok() {
        std::thread::Builder::new()
            .name("log-writer".into())
            .spawn(move || run_writer(receiver, info, error))?;
    }
    Ok(())
}

/// Keeps a log that grew without limit under an older version, instead of
/// rotating it away, so nothing is lost when the size cap first applies.
fn archive_oversized(path: &str, max_bytes: u64) -> io::Result<()> {
    let Ok(metadata) = fs::metadata(path) else {
        return Ok(());
    };
    if metadata.len() <= max_bytes * 2 {
        return Ok(());
    }
    let stem = Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("log");
    let archived = format!("logs/{stem}-before-{}.log", Local::now().format("%Y%m%d-%H%M%S"));
    fs::rename(path, archived)
}

struct RotatingFile {
    path: &'static str,
    max_bytes: u64,
    written: u64,
    writer: BufWriter<File>,
}

impl RotatingFile {
    fn open(path: &'static str, max_bytes: u64) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            max_bytes,
            written,
            writer: BufWriter::new(file),
        })
    }

    fn write_line(&mut self, line: &str) {
        if self.written >= self.max_bytes {
            self.rotate();
        }
        if writeln!(self.writer, "{line}").is_ok() {
            self.written += line.len() as u64 + 1;
        }
    }

    /// Moves the full file to `<name>.1.log`, replacing the previous one.
    fn rotate(&mut self) {
        let _ = self.writer.flush();
        let previous = self.path.replace(".log", ".1.log");
        let _ = fs::remove_file(&previous);
        let _ = fs::rename(self.path, &previous);
        if let Ok(file) = OpenOptions::new().create(true).append(true).open(self.path) {
            self.writer = BufWriter::new(file);
            self.written = 0;
        }
    }

    fn flush(&mut self) {
        let _ = self.writer.flush();
    }
}

fn run_writer(receiver: Receiver<(Level, String)>, mut info: RotatingFile, mut error: RotatingFile) {
    loop {
        let (level, line) = match receiver.recv_timeout(Duration::from_millis(500)) {
            Ok(entry) => entry,
            Err(RecvTimeoutError::Timeout) => {
                info.flush();
                error.flush();
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let dropped = DROPPED.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            let note = format!("[{}] [ERROR] log.rs — dropped {dropped} log line(s) while the disk was slow", timestamp());
            eprintln!("{note}");
            error.write_line(&note);
        }
        match level {
            Level::Info => info.write_line(&line),
            Level::Error => {
                eprintln!("{line}");
                error.write_line(&line);
                error.flush();
            }
        }
    }
    info.flush();
    error.flush();
}

fn timestamp() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

fn enqueue(level: Level, entry: String) {
    match QUEUE.get() {
        Some(queue) => {
            if queue.try_send((level, entry)).is_err() {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
        // Before init (tests and early startup) there is no writer thread.
        None => match level {
            Level::Info => println!("{entry}"),
            Level::Error => eprintln!("{entry}"),
        },
    }
}

pub fn write_info(message: &str, file: &str, line: u32) {
    enqueue(
        Level::Info,
        format!("[{}] [INFO] {}:{} — {}", timestamp(), file, line, message),
    );
}

pub fn write_error(message: &str, file: &str, line: u32) {
    enqueue(
        Level::Error,
        format!("[{}] [ERROR] {}:{} — {}", timestamp(), file, line, message),
    );
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => {{
        $crate::log::write_info(
            &format!($($arg)*),
            file!(),
            line!(),
        );
    }};
}

#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => {{
        $crate::log::write_error(
            &format!($($arg)*),
            file!(),
            line!(),
        );
    }};
}
