//! A bounded writer per process. No filesystem work on the observation path.
//! Files have exactly one writer, even with multiple simultaneous CLI clients.
use super::*;
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

const PART: u64 = 512 * 1024;
const PARTS: usize = 10;
const INCIDENTS: usize = 3;
const HISTORY_MS: u64 = 24 * 3600 * 1000;
const MAX_FRAMES: usize = 16_000;
const RECENT: usize = 1024;
static INSTALLED: OnceLock<Recorder> = OnceLock::new();
static RUN: LazyLock<u64> = LazyLock::new(next_id);
static START: LazyLock<Instant> = LazyLock::new(Instant::now);
static SEQ: AtomicU64 = AtomicU64::new(1);
static MISSED: AtomicU64 = AtomicU64::new(0);
static QUEUED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicBool = AtomicBool::new(false);
static BUFFER: Mutex<VecDeque<Frame>> = Mutex::new(VecDeque::new());

pub(super) fn next_id() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
        >> 12
}
#[cfg(unix)]
pub(crate) fn cursor() -> (u64, u64) {
    (*RUN, SEQ.load(Ordering::Acquire))
}
pub(super) fn utc() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(millis)
        .unwrap_or(0)
}
#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq, Type)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Ui,
    Cli,
    Vpn,
    Service,
}
impl Role {
    fn directory(self) -> &'static str {
        match self {
            Self::Ui => "ui",
            Self::Cli => "cli",
            Self::Vpn => "vpn",
            Self::Service => "service",
        }
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) struct Frame {
    pub source: Role,
    pub run: u64,
    pub seq: u64,
    pub at: u64,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    #[serde(flatten)]
    pub data: Fact,
}
impl Frame {
    fn new(source: Role, data: Fact) -> Self {
        Self {
            source,
            run: *RUN,
            seq: SEQ.fetch_add(1, Ordering::Relaxed),
            at: utc(),
            elapsed_ms: millis(START.elapsed()),
            pinned: false,
            data,
        }
    }
}
#[derive(Serialize, Deserialize, Default)]
pub(super) struct Snapshot {
    pub frames: Vec<Frame>,
    pub missed: u64,
    pub malformed: u64,
    pub storage_failed: bool,
    pub truncated: bool,
}
impl Snapshot {
    pub fn normalize(&mut self) {
        self.frames
            .sort_unstable_by_key(|r| (r.at, r.run, r.seq, !r.pinned));
        self.frames.dedup_by_key(|r| (r.run, r.seq));
        let excess = self.frames.len().saturating_sub(MAX_FRAMES);
        if excess != 0 {
            self.truncated = true;
            // Keep the most recent state transitions and marked windows in
            // preference to periodic measurements.
            let mut remove = excess;
            self.frames.retain(|f| {
                if remove > 0
                    && matches!(
                        f.data,
                        Fact::Traffic { .. } | Fact::Transport { .. } | Fact::Resources { .. }
                    )
                    && !f.pinned
                {
                    remove -= 1;
                    false
                } else {
                    true
                }
            });
            self.frames.drain(..remove);
        }
    }
}
enum Msg {
    Entry(Box<Frame>),
    Flush(mpsc::SyncSender<()>),
}
struct Recorder {
    root: PathBuf,
    role: Role,
    tx: mpsc::SyncSender<Msg>,
}
pub fn init(root: &Path, role: Role) {
    let rec = INSTALLED.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(512);
        let root = root.join("diagnostics-v2");
        let dir = root.join(role.directory());
        if std::thread::Builder::new()
            .name("diagnostic-writer".into())
            .spawn(move || writer(dir, rx))
            .is_err()
        {
            FAILED.store(true, Ordering::Relaxed);
        }
        let previous = std::panic::take_hook();
        let panics = root.join(role.directory());
        std::panic::set_hook(Box::new(move |info| {
            // Never wait on the queue or on a lock held by a panicking task.
            // Don't persist the panic message, paths or crash dump.
            static SEEN: AtomicBool = AtomicBool::new(false);
            if !SEEN.swap(true, Ordering::Relaxed) {
                let line = info
                    .location()
                    .map(|loc| u64::from(loc.line()))
                    .unwrap_or(0);
                let frame = Frame::new(
                    role,
                    Fact::Event {
                        name: code("process"),
                        result: code("panic"),
                        id: line,
                        duration_ms: None,
                        carrier: None,
                    },
                );
                if let Ok(mut file) = create(&panics, frame.run, frame.seq) {
                    let _ = serde_json::to_writer(&mut file, &frame);
                    let _ = file.write_all(b"\n");
                    let _ = file.sync_data();
                }
            }
            previous(info)
        }));
        Recorder { root, role, tx }
    });
    if rec.role == role {
        note("process", "start")
    }
}

pub(super) fn emit(data: Fact) {
    let recorder = INSTALLED.get();
    let frame = Frame::new(recorder.map_or(Role::Ui, |r| r.role), data);
    submit(recorder, frame);
}
fn submit(recorder: Option<&Recorder>, frame: Frame) {
    // Recent events are also available if the disk is full or not configured.
    {
        let mut buf = BUFFER.lock().unwrap_or_else(|e| e.into_inner());
        if buf.len() == RECENT {
            buf.pop_front();
        }
        buf.push_back(frame);
    }
    if let Some(r) = recorder {
        let depth = QUEUED.fetch_add(1, Ordering::Relaxed);
        if (depth >= 448 && !matches!(frame.data, Fact::Event { .. }))
            || r.tx.try_send(Msg::Entry(Box::new(frame))).is_err()
        {
            QUEUED.fetch_sub(1, Ordering::Relaxed);
            MISSED.fetch_add(1, Ordering::Relaxed);
        }
    }
}
fn flush(r: &Recorder) {
    let (tx, rx) = mpsc::sync_channel(1);
    if r.tx.try_send(Msg::Flush(tx)).is_err()
        || rx.recv_timeout(Duration::from_millis(500)).is_err()
    {
        FAILED.store(true, Ordering::Relaxed);
    }
}
pub fn shutdown() {
    if let Some(r) = INSTALLED.get() {
        note("process", "exit");
        flush(r);
    }
}

fn create(dir: &Path, run: u64, seq: u64) -> io::Result<File> {
    let mut folder = fs::DirBuilder::new();
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        folder.mode(0o700);
        options.mode(0o600);
    }
    folder.recursive(true).create(dir)?;
    options
        .create_new(true)
        .write(true)
        .open(dir.join(format!("{run:013x}-{seq:016x}.jsonl")))
}
fn parts(dir: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let e = entry?;
        let name = e.file_name();
        let Some(name) = name.to_str().and_then(|n| n.strip_suffix(".jsonl")) else {
            continue;
        };
        if name.len() != 30
            || !name.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit())
            || !e.file_type()?.is_file()
        {
            continue;
        }
        let modified = e
            .metadata()?
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        out.push((millis(modified), e.path()));
    }
    out.sort_unstable_by(|a, b| b.cmp(a));
    Ok(out)
}
fn prune(dir: &Path, limit: usize) {
    let cutoff = utc().saturating_sub(HISTORY_MS);
    if let Ok(all) = parts(dir) {
        for (i, (at, path)) in all.into_iter().enumerate() {
            if i >= limit || at < cutoff {
                let _ = fs::remove_file(path);
            }
        }
    }
}
/// Keep a short window around a loss or a bookmark even if normal traffic
/// rotates through the entire history. Adjacent triggers share a window.
struct Incident {
    file: BufWriter<File>,
    through: u64,
    bytes: u64,
}
impl Incident {
    fn append(&mut self, row: &Frame) -> io::Result<()> {
        let mut retained = *row;
        retained.pinned = true;
        let bytes = serde_json::to_vec(&retained)?;
        let len = bytes.len() as u64 + 1;
        if self.bytes + len > PART {
            self.bytes = PART;
            return Ok(());
        }
        self.file.write_all(&bytes)?;
        self.file.write_all(b"\n")?;
        self.bytes += len;
        Ok(())
    }
    fn update(slot: &mut Option<Self>, dir: &Path, row: &Frame) -> io::Result<()> {
        if slot
            .as_ref()
            .is_some_and(|s| s.through < row.elapsed_ms || s.bytes >= PART)
            && let Some(mut previous) = slot.take()
        {
            previous.file.flush()?;
        }
        let trigger = matches!(
            row.data,
            Fact::Event {
                name: Code("mark" | "carrier_lost"),
                ..
            } | Fact::Event {
                name: Code("rx_silence"),
                result: Code("observed"),
                ..
            } | Fact::Event {
                name: Code("webview"),
                result: Code("js_error" | "vue_error" | "rejected_promise"),
                ..
            } | Fact::Event {
                name: Code("unwind"),
                result: Code("peer_lost" | "tunnel_died" | "peer_silent" | "recovery_failed"),
                ..
            }
        );
        if trigger && slot.is_none() {
            let file = create(dir, row.run, row.seq)?;
            prune(dir, INCIDENTS);
            let mut pin = Self {
                file: BufWriter::new(file),
                through: row.elapsed_ms + 30_000,
                bytes: 0,
            };
            let preceding: Vec<_> = BUFFER
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|v| {
                    v.run == row.run
                        && v.seq < row.seq
                        && v.elapsed_ms >= row.elapsed_ms.saturating_sub(60_000)
                })
                .rev()
                .take(384)
                .copied()
                .collect();
            for item in preceding.iter().rev() {
                pin.append(item)?;
            }
            *slot = Some(pin);
        }
        if let Some(pin) = slot {
            pin.append(row)?;
        }
        Ok(())
    }
}

fn writer(dir: PathBuf, rx: mpsc::Receiver<Msg>) {
    let incidents = dir.join("incidents");
    prune(&incidents, INCIDENTS);
    let mut pin = None;
    let mut current: Option<BufWriter<File>> = None;
    let mut size = 0;
    let mut bytes = Vec::with_capacity(1024);
    let mut last = Instant::now();
    let mut dirty = false;
    loop {
        let msg = if dirty {
            rx.recv_timeout(Duration::from_secs(2).saturating_sub(last.elapsed()))
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        let mut reply = None;
        let force;
        match msg {
            Ok(Msg::Entry(frame)) => {
                QUEUED.fetch_sub(1, Ordering::Relaxed);
                if Incident::update(&mut pin, &incidents, &frame).is_err() {
                    FAILED.store(true, Ordering::Relaxed);
                    pin = None;
                }
                bytes.clear();
                if serde_json::to_writer(&mut bytes, &frame).is_err() {
                    MISSED.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                bytes.push(b'\n');
                if current.is_none() || size + bytes.len() as u64 > PART {
                    if let Some(mut file) = current.take()
                        && file.flush().is_err()
                    {
                        FAILED.store(true, Ordering::Relaxed);
                    }
                    match create(&dir, frame.run, frame.seq) {
                        Ok(f) => {
                            current = Some(BufWriter::new(f));
                            size = 0;
                            prune(&dir, PARTS);
                        }
                        Err(_) => {
                            FAILED.store(true, Ordering::Relaxed);
                            continue;
                        }
                    }
                }
                if let Some(f) = current.as_mut() {
                    if f.write_all(&bytes).is_err() {
                        FAILED.store(true, Ordering::Relaxed);
                        current = None;
                        continue;
                    }
                    size += bytes.len() as u64;
                    dirty = true;
                }
                force = matches!(frame.data, Fact::Event { .. });
            }
            Ok(Msg::Flush(tx)) => {
                force = true;
                reply = Some(tx);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => force = true,
        }
        if force || last.elapsed() >= Duration::from_secs(2) {
            if let Some(f) = current.as_mut()
                && f.flush().is_err()
            {
                FAILED.store(true, Ordering::Relaxed);
                current = None;
            }
            if let Some(incident) = &mut pin
                && incident.file.flush().is_err()
            {
                FAILED.store(true, Ordering::Relaxed);
                pin = None;
            }
            dirty = false;
            last = Instant::now();
        }
        if let Some(tx) = reply {
            let _ = tx.send(());
        }
    }
}
fn read(dir: &Path, role: Role, out: &mut Snapshot) {
    read_parts(dir, role, out, PARTS);
    read_parts(&dir.join("incidents"), role, out, INCIDENTS);
}
fn read_parts(dir: &Path, role: Role, out: &mut Snapshot, limit: usize) {
    let cutoff = utc().saturating_sub(HISTORY_MS);
    let all = match parts(dir) {
        Ok(v) => v,
        Err(e) => {
            out.storage_failed |= e.kind() != io::ErrorKind::NotFound;
            return;
        }
    };
    out.truncated |= limit == PARTS && all.len() >= limit;
    for (_, path) in all.into_iter().take(limit).filter(|p| p.0 >= cutoff) {
        use std::io::Read;
        let mut buf = Vec::new();
        if File::open(path)
            .and_then(|f| f.take(PART + 1).read_to_end(&mut buf))
            .is_err()
        {
            out.storage_failed = true;
            continue;
        }
        for line in buf.split_inclusive(|b| *b == b'\n') {
            if line.len() > 4096 || !line.ends_with(b"\n") {
                out.malformed += 1;
                continue;
            }
            match serde_json::from_slice::<Frame>(line) {
                Ok(row) if row.source == role => {
                    if row.at >= cutoff {
                        out.frames.push(row);
                    }
                }
                Ok(_) => {}
                Err(_) => out.malformed += 1,
            }
        }
    }
}
pub(super) fn snapshot() -> Snapshot {
    let mut out = Snapshot::default();
    if let Some(r) = INSTALLED.get() {
        flush(r);
        read(&r.root.join(r.role.directory()), r.role, &mut out);
        if matches!(r.role, Role::Ui | Role::Cli) {
            let other = if r.role == Role::Ui {
                Role::Cli
            } else {
                Role::Ui
            };
            read(&r.root.join(other.directory()), other, &mut out);
        }
    }
    let cutoff = utc().saturating_sub(HISTORY_MS);
    out.frames.extend(
        BUFFER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|v| v.at >= cutoff)
            .copied(),
    );
    out.missed = MISSED.load(Ordering::Relaxed);
    out.storage_failed |= FAILED.load(Ordering::Relaxed);
    out.normalize();
    out
}

#[cfg(target_os = "android")]
pub(super) fn previous_service(out: &mut Snapshot) {
    if let Some(r) = INSTALLED.get() {
        read(&r.root.join("vpn"), Role::Vpn, out);
        out.normalize();
    }
}

/// Historical process exits are observations by the next UI. Their wall time
/// belongs to the exit, not the moment when the next UI started.
#[cfg(target_os = "android")]
pub(super) fn previous_exit(at: u64, vpn: bool, reason: &'static str, status: i32) {
    let Some(r) = INSTALLED.get() else { return };
    let now = utc();
    if at > now || at < now.saturating_sub(HISTORY_MS) {
        return;
    }
    let mut frame = Frame::new(
        r.role,
        Fact::Event {
            name: code(if vpn {
                "android_vpn_exit"
            } else {
                "android_exit"
            }),
            result: code(reason),
            id: u64::try_from(status).unwrap_or(0),
            duration_ms: None,
            carrier: None,
        },
    );
    frame.at = at;
    submit(Some(r), frame);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_tail_preserves_complete_frames_and_ignores_other_sources() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = create(dir.path(), 1, 1).unwrap();
        for role in [Role::Ui, Role::Vpn] {
            let frame = Frame::new(
                role,
                Fact::Traffic {
                    id: 1,
                    carrier: code("vless"),
                    tx: 9,
                    rx: 20,
                    last_rx_age_ms: None,
                    handshake_age_ms: None,
                },
            );
            serde_json::to_writer(&mut f, &frame).unwrap();
            f.write_all(b"\n").unwrap();
        }
        f.write_all(b"{\"unclosed\":").unwrap();
        let mut history = Snapshot::default();
        read(dir.path(), Role::Vpn, &mut history);
        assert_eq!(history.frames.len(), 1);
        assert_eq!(history.malformed, 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
    #[test]
    fn bookmarks_outlive_normal_rotation_and_do_not_duplicate_events() {
        let dir = tempfile::tempdir().unwrap();
        let mut slot = None;
        let frame = Frame::new(
            Role::Vpn,
            Fact::Event {
                name: code("mark"),
                result: code("user"),
                id: 0,
                duration_ms: None,
                carrier: None,
            },
        );
        Incident::update(&mut slot, dir.path(), &frame).unwrap();
        let mut after = frame;
        after.seq += 1;
        after.data = Fact::Traffic {
            handshake_age_ms: None,
            id: 2,
            carrier: code("vless"),
            tx: 1,
            rx: 4,
            last_rx_age_ms: None,
        };
        after.elapsed_ms += 100;
        Incident::update(&mut slot, dir.path(), &after).unwrap();
        let mut late = after;
        late.seq += 1;
        late.elapsed_ms += 31_000;
        Incident::update(&mut slot, dir.path(), &late).unwrap();
        assert!(slot.is_none());
        let mut snapshot = Snapshot::default();
        snapshot.frames.push(frame);
        read(dir.path(), Role::Vpn, &mut snapshot);
        snapshot.normalize();
        let window: Vec<_> = snapshot
            .frames
            .iter()
            .filter(|f| f.seq >= frame.seq)
            .collect();
        assert_eq!(window.len(), 2);
        assert!(window.iter().all(|f| f.pinned));
    }
    #[test]
    fn rotation_limits_owned_parts_and_ignores_other_files() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..PARTS + 5 {
            create(dir.path(), 1, i as u64).unwrap();
        }
        let unrelated = dir.path().join("settings.json");
        fs::write(&unrelated, b"retained").unwrap();
        prune(dir.path(), PARTS);
        assert_eq!(parts(dir.path()).unwrap().len(), PARTS);
        assert!(unrelated.exists());
    }
}
