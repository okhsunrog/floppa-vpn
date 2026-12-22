//! Bounded process-local Foldfin history. Only typed, allowlisted observations
//! cross this boundary. No tracing records, addresses or packet data.
use crate::foldfin_config::FoldfinVpnConfig;
use foldfin::{
    auto::{Observation, Protocol},
    stats::PayloadReader,
    transport::{TransportConfig, TransportStats},
};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::{
    collections::VecDeque,
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
mod archive;
pub use archive::export;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticMode {
    #[default]
    Normal,
    Detailed,
    Research,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Type)]
pub struct DiagnosticStatus {
    pub mode: DiagnosticMode,
    pub reconnect_required: bool,
    pub samples: u32,
    pub events: u32,
    pub window_minutes: u32,
}

impl DiagnosticMode {
    fn window(self) -> u64 {
        if self == Self::Research {
            7200000
        } else {
            900000
        }
    }
    fn capacity(self) -> usize {
        match self {
            Self::Normal => 256,
            Self::Detailed => 2048,
            Self::Research => 28800,
        }
    }
}
#[derive(Clone, Copy, Serialize)]
struct Event {
    ms: u64,
    id: u64,
    name: &'static str,
    result: &'static str,
    duration_ms: Option<u64>,
    carrier: Option<&'static str>,
}
#[derive(Clone, Copy, Serialize)]
struct Network {
    ms: u64,
    kind: &'static str,
    metered: Option<bool>,
    validated: Option<bool>,
}
#[derive(Clone, Copy, Serialize)]
struct Resource {
    ms: u64,
    cpu_ms: u64,
    rss_kib: Option<u64>,
    battery_percent: Option<u8>,
    charge_uah: Option<i64>,
    charging: Option<bool>,
    screen_on: Option<bool>,
    doze: Option<bool>,
    thermal: Option<u8>,
    context_switches: Option<u64>,
    main_thread_wakeups: Option<u64>,
}
#[derive(Clone, Copy, Serialize)]
struct Profile {
    id: u64,
    ms: u64,
    region: &'static str,
    ip_version: u8,
    policy: &'static str,
    mode: DiagnosticMode,
    tuning: floppa_tunnel_config::foldfin::Tuning,
}
#[derive(Clone, Copy, Serialize)]
struct Payload {
    ms: u64,
    id: u64,
    carrier: &'static str,
    tx: u64,
    rx: u64,
    tx_packets: u64,
    rx_packets: u64,
    mtu_drops: u64,
    last_rx_age_ms: Option<u64>,
    first_rx_ms: Option<u64>,
}
#[derive(Clone, Copy)]
struct Sample {
    data: Payload,
    transport: Option<TransportStats>,
}
#[derive(Clone, Default)]
struct History {
    mode: DiagnosticMode,
    events: VecDeque<Event>,
    profiles: VecDeque<Profile>,
    samples: VecDeque<Sample>,
    network: VecDeque<Network>,
    resources: VecDeque<Resource>,
    latest_network: Option<Network>,
    live_profile: Option<Profile>,
    android_api: Option<u32>,
    live: Option<(u64, bool)>,
    evicted: u64,
}
static HISTORY: LazyLock<Mutex<History>> = LazyLock::new(Default::default);
static SKIPPED: AtomicU64 = AtomicU64::new(0);
static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
fn now() -> u64 {
    ORIGIN.elapsed().as_millis() as u64
}
fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}
fn locked() -> std::sync::MutexGuard<'static, History> {
    HISTORY.lock().unwrap_or_else(|p| p.into_inner())
}
fn trim<T>(q: &mut VecDeque<T>, max: usize, cutoff: u64, stamp: impl Fn(&T) -> u64) -> u64 {
    let old = q.len();
    while q.len() > max || q.front().is_some_and(|v| stamp(v) < cutoff) {
        q.pop_front();
    }
    (old - q.len()) as u64
}
impl History {
    fn prune(&mut self, time: u64) {
        let cut = time.saturating_sub(self.mode.window());
        self.evicted += trim(&mut self.samples, self.mode.capacity(), cut, |v| v.data.ms);
        self.evicted += trim(&mut self.events, 1024, cut, |v| v.ms);
        self.evicted += trim(&mut self.resources, 1536, cut, |v| v.ms);
        self.evicted += trim(&mut self.network, 512, cut, |v| v.ms);
        let active_id = self.live_profile.map(|p| p.id);
        self.evicted += trim(&mut self.profiles, 256, cut, |v| {
            if Some(v.id) == active_id { time } else { v.ms }
        });
        // Keep the attachment metadata of a long-lived connection while
        // discarding old observations. The original start time stays intact.
        if let Some(profile) = self.live_profile
            && self.profiles.is_empty()
            && !self.samples.is_empty()
        {
            self.profiles.push_back(profile);
        }
    }
    fn event(
        &mut self,
        id: u64,
        name: &'static str,
        result: &'static str,
        duration_ms: Option<u64>,
        carrier: Option<Protocol>,
    ) {
        let time = now();
        self.events.push_back(Event {
            ms: time,
            id,
            name,
            result,
            duration_ms,
            carrier: carrier.map(label),
        });
        self.prune(time);
    }
    fn sample(&mut self, s: Sample) {
        let time = s.data.ms;
        let detailed = s.transport.is_some();
        if let Some(prev) = self.samples.back().filter(|p| p.data.id == s.data.id) {
            let interval = match (self.mode, detailed) {
                (DiagnosticMode::Normal, _) => 5000,
                (_, false) if prev.transport.is_some() => 1500,
                (_, false) => 1000,
                (DiagnosticMode::Detailed, true) => 450,
                (DiagnosticMode::Research, true) => 0,
            };
            if time.saturating_sub(prev.data.ms) < interval {
                return;
            }
        }
        if self.samples.len() == self.mode.capacity() {
            self.samples.pop_front();
            self.evicted += 1;
        }
        self.samples.push_back(s);
        self.prune(time)
    }
}

pub fn control(mode: Option<DiagnosticMode>, clear: bool) -> DiagnosticStatus {
    let mut h = locked();
    if clear {
        *h = History {
            mode: h.mode,
            live: h.live,
            live_profile: h.live_profile,
            latest_network: h.latest_network,
            android_api: h.android_api,
            ..Default::default()
        };
        SKIPPED.store(0, Ordering::Relaxed);
    }
    if let Some(mode) = mode {
        h.mode = mode;
    }
    h.prune(now());
    DiagnosticStatus {
        mode: h.mode,
        reconnect_required: h
            .live
            .is_some_and(|(_, observing)| observing != (h.mode != DiagnosticMode::Normal)),
        samples: h.samples.len() as u32,
        events: h.events.len() as u32,
        window_minutes: (h.mode.window() / 60000) as u32,
    }
}
pub(crate) fn event(name: &'static str, result: &'static str, elapsed: Duration) {
    locked().event(0, name, result, Some(ms(elapsed)), None)
}
pub(crate) fn label(kind: Protocol) -> &'static str {
    match kind {
        Protocol::H2 => "H2",
        Protocol::H3 => "H3",
    }
}
pub(crate) fn reason(e: &foldfin::error::Error) -> &'static str {
    use foldfin::error::Error::*;
    use std::io::ErrorKind;
    match e {
        Io(io) => match io.kind() {
            ErrorKind::ConnectionReset => "reset",
            ErrorKind::ConnectionRefused => "refused",
            ErrorKind::TimedOut => "timeout",
            ErrorKind::PermissionDenied => "permission",
            _ => "io",
        },
        H2(e)
            if e.get_io()
                .is_some_and(|e| e.kind() == ErrorKind::ConnectionReset) =>
        {
            "reset"
        }
        H2(_) => "h2_error",
        Timeout("H3 VPN datagram probe") => "datagram_timeout",
        Timeout(_) => "timeout",
        Rejected(401 | 403) => "authorization",
        Rejected(_) => "rejected",
        PathMtu { .. } => "mtu",
        InvalidConfig(_) => "configuration",
        Closed => "closed",
        Tls(_) => "tls",
        Protocol(_) => "protocol",
        Unsupported(_) => "unsupported",
        _ => "other",
    }
}
pub(crate) struct Attempt {
    id: u64,
    started: Instant,
    detailed: bool,
    reader: OnceLock<(Protocol, PayloadReader)>,
    loss_recorded: AtomicBool,
}
impl Attempt {
    pub fn begin(config: &FoldfinVpnConfig, v6: bool) -> Arc<Self> {
        let mut bytes = [0u8; 8];
        if getrandom::fill(&mut bytes).is_err() {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            bytes = (NEXT.fetch_add(1, Ordering::Relaxed) << 12).to_le_bytes();
        }
        let id = u64::from_le_bytes(bytes) >> 12;
        let mut h = locked();
        let mode = h.mode;
        let region = match config.endpoint().split(':').next().unwrap_or_default() {
            "dal.okhsunrog.dev" => "dallas",
            "eu.okhsunrog.dev" => "europe",
            "sg.okhsunrog.dev" => "singapore",
            "msk.okhsunrog.ru" => "moscow",
            _ => "other",
        };
        use crate::foldfin_config::TransportPolicy::*;
        h.profiles.push_back(Profile {
            id,
            ms: now(),
            region,
            ip_version: if v6 { 6 } else { 4 },
            mode,
            tuning: config.tuning(),
            policy: match config.transport() {
                Auto => "auto",
                H2Only => "h2_only",
                H3Only => "h3_only",
            },
        });
        if let Some(net) = h.latest_network {
            h.network.push_back(Network { ms: now(), ..net });
        }
        h.event(id, "attempt", "start", None, None);
        Arc::new(Self {
            id,
            started: Instant::now(),
            detailed: mode != DiagnosticMode::Normal,
            reader: OnceLock::new(),
            loss_recorded: AtomicBool::new(false),
        })
    }
    pub fn record(
        &self,
        name: &'static str,
        outcome: &'static str,
        elapsed: Duration,
        kind: Option<Protocol>,
    ) {
        locked().event(self.id, name, outcome, Some(ms(elapsed)), kind)
    }
    pub fn observe(&self, ev: Observation) {
        match ev {
            Observation::Candidates { h2, h3, preferred } => {
                if let Some(pref) = preferred {
                    self.record("auto", "cooldown", Duration::ZERO, Some(pref));
                } else {
                    for (p, delay) in [(Protocol::H2, h2), (Protocol::H3, h3)] {
                        locked().event(
                            self.id,
                            "candidate",
                            if delay.is_some() { "ok" } else { "unavailable" },
                            delay.map(ms),
                            Some(p),
                        )
                    }
                }
            }
            Observation::ConnectIp {
                protocol,
                elapsed,
                success,
            } => self.record(
                "connect_ip",
                if success { "ok" } else { "failed" },
                elapsed,
                Some(protocol),
            ),
        }
    }
    pub fn ready(&self, kind: Protocol, reader: Option<PayloadReader>) {
        if let Some(r) = reader {
            let _ = self.reader.set((kind, r));
        }
        let mut h = locked();
        h.live = Some((self.id, self.detailed));
        h.live_profile = h.profiles.back().copied().filter(|p| p.id == self.id);
        #[cfg(target_os = "linux")]
        linux_sampler(self.id);
        h.event(
            self.id,
            "attached",
            "ok",
            Some(ms(self.started.elapsed())),
            Some(kind),
        )
    }
    pub fn lost(&self, code: &'static str) {
        if !self.loss_recorded.swap(true, Ordering::Relaxed) {
            self.snapshot(None, true);
            if let Some((kind, reader)) = self.reader.get()
                && let Some(age) = reader.snapshot().since_last_rx_payload
            {
                self.record("rx_silence", "observed", age, Some(*kind));
            }
            self.record(
                "carrier_lost",
                code,
                self.started.elapsed(),
                self.reader.get().map(|p| p.0),
            );
        }
    }
    pub fn install(self: &Arc<Self>, kind: Protocol, policy: &mut TransportConfig) {
        if !self.detailed {
            return;
        }
        let this = self.clone();
        policy.on_sample = Some(Arc::new(move |stats| {
            if this.reader.get().is_some_and(|(k, _)| *k == kind) {
                this.poll(Some(stats));
            }
        }));
    }
    pub fn poll(&self, sample: Option<TransportStats>) {
        self.snapshot(sample, false)
    }
    fn snapshot(&self, sample: Option<TransportStats>, final_point: bool) {
        let Some((kind, r)) = self.reader.get() else {
            return;
        };
        let Ok(mut h) = HISTORY.try_lock() else {
            SKIPPED.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if h.live.map(|v| v.0) != Some(self.id)
            || (sample.is_some() && h.mode == DiagnosticMode::Normal)
        {
            return;
        }
        let s = r.snapshot();
        let (tx_packets, rx_packets) = r.packets();
        let data = Payload {
            ms: now(),
            id: self.id,
            carrier: label(*kind),
            tx: s.tx_bytes,
            rx: s.rx_bytes,
            mtu_drops: s.mtu_drops,
            tx_packets,
            rx_packets,
            last_rx_age_ms: s.since_last_rx_payload.map(ms),
            first_rx_ms: r
                .first_rx_after()
                .map(|first| ms(self.started.elapsed().saturating_sub(s.uptime) + first)),
        };
        if final_point {
            if h.samples.back().is_none_or(|p| {
                p.data.id != data.id
                    || (p.data.tx, p.data.rx, p.data.mtu_drops)
                        != (data.tx, data.rx, data.mtu_drops)
            }) {
                h.samples.push_back(Sample {
                    data,
                    transport: None,
                });
                h.prune(data.ms)
            }
        } else {
            h.sample(Sample {
                data,
                transport: sample,
            });
        }
    }
    pub fn finish(&self, code: &'static str) {
        self.snapshot(None, true);
        let mut h = locked();
        if h.live.is_some_and(|v| v.0 == self.id) {
            h.live = None;
            h.live_profile = None;
        }
        h.event(
            self.id,
            "ended",
            code,
            Some(ms(self.started.elapsed())),
            self.reader.get().map(|p| p.0),
        )
    }
}

/// Only coarse values from the underlying physical network are accepted.
pub fn network(kind: i32, metered: bool, validated: bool, api: u32) {
    let kind = match kind {
        0 => "offline",
        1 => "wifi",
        2 => "cellular",
        3 => "ethernet",
        4 => "lte",
        5 => "5g",
        _ => "unknown",
    };
    let (metered, validated) = (
        (api != 0).then_some(metered),
        (api != 0).then_some(validated),
    );
    let mut h = locked();
    h.android_api = (api != 0).then_some(api);
    if h.latest_network
        .is_some_and(|n| (n.kind, n.metered, n.validated) == (kind, metered, validated))
    {
        return;
    }
    let net = Network {
        ms: now(),
        kind,
        metered,
        validated,
    };
    h.latest_network = Some(net);
    if h.live.is_some() {
        h.network.push_back(net);
        h.prune(now());
    }
}
pub fn resource_interval() -> u32 {
    let h = locked();
    match (h.live, h.mode) {
        (None, _) | (_, DiagnosticMode::Normal) => 0,
        (_, DiagnosticMode::Detailed) => 15,
        (_, DiagnosticMode::Research) => 5,
    }
}
pub struct DeviceSample {
    pub cpu_ms: u64,
    pub battery_percent: i32,
    pub charge_uah: i64,
    pub charging: bool,
    pub screen_on: bool,
    pub doze: bool,
    pub thermal: i32,
}
pub fn resources(s: DeviceSample) {
    // Some kernels omit scheduler statistics or restrict /proc. Missing is
    // distinct from zero, and a task wakeup is not a device wake from sleep.
    let main_thread_wakeups = std::fs::read_to_string("/proc/self/sched")
        .ok()
        .and_then(|v| {
            v.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                if key.trim() == "se.statistics.nr_wakeups" || key.trim() == "se.nr_wakeups" {
                    value.trim().parse::<u64>().ok()
                } else {
                    None
                }
            })
        });
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let stat = |key: &str| -> Option<u64> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    };
    let mut h = locked();
    if h.live.is_none() || h.mode == DiagnosticMode::Normal {
        return;
    }
    h.resources.push_back(Resource {
        ms: now(),
        cpu_ms: s.cpu_ms,
        rss_kib: stat("VmRSS:"),
        battery_percent: (0..=100)
            .contains(&s.battery_percent)
            .then_some(s.battery_percent as u8),
        charge_uah: (s.charge_uah > 0).then_some(s.charge_uah),
        charging: cfg!(target_os = "android").then_some(s.charging),
        screen_on: cfg!(target_os = "android").then_some(s.screen_on),
        doze: cfg!(target_os = "android").then_some(s.doze),
        thermal: u8::try_from(s.thermal).ok(),
        main_thread_wakeups,
        context_switches: stat("voluntary_ctxt_switches:")
            .zip(stat("nonvoluntary_ctxt_switches:"))
            .map(|(a, b)| a + b),
    });
    h.prune(now())
}

#[cfg(target_os = "linux")]
fn linux_sampler(id: u64) {
    // Owned by the tunnel process, independent of UI clients and long polls.
    tokio::spawn(async move {
        loop {
            if !locked().live.is_some_and(|v| v.0 == id) {
                break;
            }
            let seconds = resource_interval();
            let _ = tokio::task::spawn_blocking(move || {
                if !locked().live.is_some_and(|v| v.0 == id) {
                    return;
                }
                if let Ok(routes) = std::fs::read_to_string("/proc/net/route")
                    && let Some(dev) = routes.lines().find_map(|l| {
                        let mut fields = l.split_whitespace();
                        let name = fields.next()?;
                        (fields.next()? == "00000000").then_some(name)
                    })
                {
                    let kind = if dev.starts_with("wl") {
                        1
                    } else if dev.starts_with("ww") {
                        2
                    } else if dev.starts_with("eth") || dev.starts_with("en") {
                        3
                    } else {
                        -1
                    };
                    network(kind, false, false, 0);
                }
                if seconds == 0 {
                    return;
                }
                let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
                // SAFETY: clock_gettime initializes the whole record on success.
                if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, ts.as_mut_ptr()) }
                    == 0
                {
                    let ts = unsafe { ts.assume_init() };
                    resources(DeviceSample {
                        cpu_ms: ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000,
                        battery_percent: -1,
                        charge_uah: -1,
                        charging: false,
                        screen_on: false,
                        doze: false,
                        thermal: -1,
                    });
                }
            })
            .await;
            if seconds == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(seconds.into())).await;
        }
    });
}
