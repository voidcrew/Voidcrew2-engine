//! Opt-in command timings. The VM only tries a bounded send; a worker writes text.
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CAPACITY: usize = 8192;
const MAX_BYTES: usize = 256 * 1024 * 1024;
const FLUSH_EVERY: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug)]
pub(crate) struct CommandTrace {
    id: u64,
    connection: u64,
    kind: &'static str,
    code: u32,
    received: Instant,
}

struct Event {
    command: CommandTrace,
    phase: &'static str,
    at: Instant,
    span: Option<Duration>,
    backlog: usize,
    tick: Option<u64>,
    label: Option<String>,
}

enum Message { Event(Event), Stop }

struct Log {
    tx: mpsc::SyncSender<Message>,
    dropped: Arc<AtomicU64>,
    sequence: AtomicU64,
    worker: Mutex<Option<JoinHandle<()>>>,
}

static LOG: OnceLock<Option<Log>> = OnceLock::new();

fn logger() -> Option<&'static Log> {
    LOG.get_or_init(|| {
        let path = std::path::PathBuf::from(std::env::var_os("RUSTYOND_INPUT_LOG")?);
        let file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(error) => { eprintln!("[input-trace] cannot create {}: {error}", path.display()); return None; }
        };
        let (tx, rx) = mpsc::sync_channel(CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let losses = dropped.clone();
        let start = Instant::now();
        let unix_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        let worker = match thread::Builder::new().name("rustyond-input-log".into()).spawn(move || {
            crate::crash_record::thread_role("input-log");
            if let Err(error) = write_events(file, rx, losses, start, unix_ms) {
                eprintln!("[input-trace] writer stopped: {error}");
            }
        }) {
            Ok(worker) => worker,
            Err(error) => { eprintln!("[input-trace] cannot start writer: {error}"); return None; }
        };
        eprintln!("[input-trace] writing {} (bounded, async; no command arguments)", path.display());
        Some(Log { tx, dropped, sequence: AtomicU64::new(1), worker: Mutex::new(Some(worker)) })
    }).as_ref()
}

pub(crate) fn received(connection: u64, kind: &'static str, code: u32, at: Instant) -> Option<CommandTrace> {
    let log = logger()?;
    let command = CommandTrace { id: log.sequence.fetch_add(1, Ordering::Relaxed), connection, kind, code, received: at };
    command.record("received", None, 0, None, None);
    Some(command)
}

impl CommandTrace {
    pub(crate) fn record(self, phase: &'static str, span: Option<Duration>, backlog: usize, tick: Option<u64>, label: Option<&str>) {
        let Some(log) = logger() else { return };
        let event = Event { command: self, phase, at: Instant::now(), span, backlog, tick, label: label.map(str::to_owned) };
        if log.tx.try_send(Message::Event(event)).is_err() {
            log.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn write_events(file: File, rx: mpsc::Receiver<Message>, dropped: Arc<AtomicU64>, start: Instant, unix_ms: u128) -> io::Result<()> {
    use std::collections::HashMap;
    let mut out = BufWriter::new(file);
    writeln!(out, "# rustyond input trace v1; origin_unix_ms={unix_ms}; limit_bytes={MAX_BYTES}")?;
    writeln!(out, "# received=socket-read timestamp; dispatch=first DM slice; flush_boundary=next server flush attempt, not client acknowledgement or rendering")?;
    writeln!(out, "id\tconnection\tkind\tcode\tphase\tat_us\tinput_gap_us\tage_us\tspan_us\tbacklog\ttick\tproc")?;
    out.flush()?;
    let mut bytes = 0;
    let mut flushed = Instant::now();
    let mut previous = HashMap::new();
    loop {
        let stop = match rx.recv_timeout(FLUSH_EVERY) {
            Ok(Message::Event(event)) => {
                let command = event.command;
                let gap = if event.phase == "received" {
                    previous.insert(command.connection, command.received)
                        .map(|at| command.received.saturating_duration_since(at).as_micros().to_string())
                } else { None };
                let label = event.label.unwrap_or_default().replace(['\t', '\r', '\n'], " ");
                let line = format!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                    command.id, command.connection, command.kind, command.code, event.phase,
                    event.at.saturating_duration_since(start).as_micros(), gap.unwrap_or_default(),
                    event.at.saturating_duration_since(command.received).as_micros(),
                    event.span.map(|d| d.as_micros().to_string()).unwrap_or_default(), event.backlog,
                    event.tick.map(|tick| tick.to_string()).unwrap_or_default(), label);
                if bytes + line.len() > MAX_BYTES {
                    writeln!(out, "# byte limit reached; remaining events are not retained")?;
                    eprintln!("[input-trace] byte limit reached; logging stopped");
                    break;
                }
                out.write_all(line.as_bytes())?;
                bytes += line.len();
                false
            }
            Ok(Message::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => true,
            Err(mpsc::RecvTimeoutError::Timeout) => false,
        };
        if stop || flushed.elapsed() >= FLUSH_EVERY {
            let losses = dropped.swap(0, Ordering::Relaxed);
            if losses != 0 { writeln!(out, "# dropped_events={losses}")?; }
            out.flush()?;
            flushed = Instant::now();
        }
        if stop { break; }
    }
    out.flush()
}

pub(crate) fn shutdown() {
    let Some(Some(log)) = LOG.get() else { return };
    if let Some(worker) = log.worker.lock().unwrap().take() {
        // Only shutdown may wait; normal VM tracing always uses try_send.
        let _ = log.tx.send(Message::Stop);
        if worker.join().is_err() { eprintln!("[input-trace] writer panicked"); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_preserves_command_identity_gaps_and_spans() {
        let path = std::env::temp_dir().join(format!("rustyond-input-{}-{}.txt", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let file = OpenOptions::new().write(true).create_new(true).open(&path).unwrap();
        let (tx, rx) = mpsc::sync_channel(4);
        let start = Instant::now();
        let dropped = Arc::new(AtomicU64::new(2));
        for id in 1..=2 {
            let received = start + Duration::from_millis(id * 10);
            tx.send(Message::Event(Event {
                command: CommandTrace { id, connection: 7, kind: "move", code: 4, received },
                phase: "received", at: received + Duration::from_millis(2), span: Some(Duration::from_millis(3)),
                backlog: 0, tick: Some(9), label: Some("test\tproc".into()),
            })).unwrap();
        }
        tx.send(Message::Stop).unwrap();
        write_events(file, rx, dropped, start, 100).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(text.contains("1\t7\tmove\t4\treceived\t12000\t\t2000\t3000\t0\t9\ttest proc"));
        assert!(text.contains("2\t7\tmove\t4\treceived\t22000\t10000\t2000\t3000\t0\t9\ttest proc"));
        assert!(text.contains("# dropped_events=2"));
    }
}
