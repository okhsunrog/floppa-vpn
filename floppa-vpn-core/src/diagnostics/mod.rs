//! One local history for application, actor, platform and transport observations.
//! Producers cannot submit log text, addresses, packet contents or credentials.
mod archive;
mod engine;
mod recorder;
mod traffic;
pub(crate) use engine::{Attempt, reason};
pub use recorder::{Role, init, shutdown};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum UiEvent {
    Ready,
    JsError,
    RejectedPromise,
    VueError,
    ApiUnavailable,
    ApiRejected,
}

pub fn ui_event(event: UiEvent) {
    note(
        "webview",
        match event {
            UiEvent::Ready => "ready",
            UiEvent::JsError => "js_error",
            UiEvent::RejectedPromise => "rejected_promise",
            UiEvent::VueError => "vue_error",
            UiEvent::ApiUnavailable => "api_unavailable",
            UiEvent::ApiRejected => "api_rejected",
        },
    );
}

// Every string on disk and on the wire is selected from this vocabulary. In
// particular, never deserialize a string from a damaged journal as a new label.
macro_rules! vocabulary {
    ($($label:literal),* $(,)?) => {
        fn label(value:&str)->&'static str {
            match value { $($label => $label,)* _ => "unknown" }
        }
    }
}
vocabulary![
    "process",
    "start",
    "exit",
    "panic",
    "webview",
    "js_error",
    "rejected_promise",
    "vue_error",
    "api_unavailable",
    "api_rejected",
    "android_exit",
    "android_vpn_exit",
    "exception",
    "anr",
    "native_crash",
    "signal",
    "low_memory",
    "self_exit",
    "updated",
    "system",
    "java_exception",
    "service",
    "created",
    "destroyed",
    "revoked",
    "mark",
    "user",
    "link",
    "online",
    "offline",
    "intent",
    "up",
    "down",
    "suspend",
    "accepted",
    "rejected",
    "cycle",
    "resolve",
    "ready",
    "literal",
    "failed",
    "resolve_failed",
    "cancelled",
    "interrupted",
    "timeout",
    "error",
    "ok",
    "attempt",
    "phase",
    "preparing",
    "starting",
    "configuring",
    "verifying",
    "actor",
    "idle",
    "connecting",
    "connected",
    "recovering",
    "retrying",
    "unwind",
    "intent_down",
    "intent_changed",
    "attempt_timeout",
    "network_lost",
    "attempt_crashed",
    "tunnel_died",
    "peer_lost",
    "peer_silent",
    "recovery_failed",
    "usurped",
    "foreign_tunnel",
    "wrong_protocol",
    "crash_recovery",
    "stale",
    "crashed",
    "recovery",
    "carrier_error",
    "control_stream_ended",
    "peer_cancelled",
    "slot_busy",
    "last_known",
    "packet_device_closed",
    "closed",
    "permission",
    "configuration",
    "protocol",
    "authorization",
    "mtu",
    "unsupported",
    "tls",
    "reset",
    "refused",
    "io",
    "h2_error",
    "other",
    "prepare_socket",
    "tcp",
    "tls_h2",
    "quic_tls_h3",
    "connect_ip",
    "attach",
    "attached",
    "first_rx",
    "probe",
    "rx_silence",
    "observed",
    "carrier_lost",
    "lost",
    "network_changed",
    "datagram_timeout",
    "candidate",
    "unavailable",
    "auto",
    "cooldown",
    "selected",
    "ended",
    "stop",
    "dropped",
    "replaced",
    "H2",
    "H3",
    "wireguard",
    "amneziawg",
    "vless",
    "foldfin",
    "wifi",
    "cellular",
    "ethernet",
    "lte",
    "5g",
    "gap",
    "resumed",
    "counter_reset",
    "missing",
    "owner",
    "unreachable",
    "restored",
    "result",
    "ui_absent",
    "endpoint_unavailable",
    "connection_rejected",
    "abandoned",
    "transport",
    "switch",
    "owner_restart",
    "h2_faster",
    "h3_preferred",
    "only_h2",
    "only_h3",
    "candidate_retry",
    "stopped",
    "rollback",
    "complete",
    "incomplete",
    "platform",
    "dns",
    "routes",
    "tun",
    "verify",
    "check",
    "dallas",
    "europe",
    "singapore",
    "moscow",
    "h2_only",
    "h3_only",
    "cubic",
    "bbr",
    "new_reno",
];
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
struct Code(&'static str);
impl<'de> Deserialize<'de> for Code {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(de)?;
        Ok(Self(label(&raw)))
    }
}
fn code(s: &'static str) -> Code {
    Code(label(s))
}
fn millis(d: Duration) -> u64 {
    d.as_millis() as u64
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Fact {
    Event {
        name: Code,
        result: Code,
        id: u64,
        duration_ms: Option<u64>,
        carrier: Option<Code>,
    },
    Network {
        medium: Code,
        metered: Option<bool>,
        validated: Option<bool>,
        api: u32,
    },
    Resources {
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
    },
    Traffic {
        handshake_age_ms: Option<u64>,
        id: u64,
        carrier: Code,
        tx: u64,
        rx: u64,
        last_rx_age_ms: Option<u64>,
    },
    Profile {
        id: u64,
        region: Code,
        ip_version: u8,
        policy: Code,
        tuning: floppa_tunnel_config::foldfin::Tuning,
    },
    Transport {
        id: u64,
        carrier: Code,
        tx: u64,
        rx: u64,
        tx_packets: u64,
        rx_packets: u64,
        mtu_drops: u64,
        last_rx_age_ms: Option<u64>,
        wire: Option<engine::Wire>,
    },
}

pub(crate) fn record(
    id: u64,
    name: &'static str,
    result: &'static str,
    duration_ms: Option<u64>,
    carrier: Option<&'static str>,
) {
    recorder::emit(Fact::Event {
        name: code(name),
        result: code(result),
        id,
        duration_ms,
        carrier: carrier.map(code),
    });
}
pub(crate) fn note(name: &'static str, result: &'static str) {
    record(0, name, result, None, None)
}
pub(crate) fn event(name: &'static str, result: &'static str, d: Duration) {
    record(0, name, result, Some(millis(d)), None)
}
pub(crate) fn scoped(id: u64, name: &'static str, result: &'static str, protocol: &'static str) {
    record(id, name, result, None, Some(protocol))
}
pub(crate) struct Operation {
    id: u64,
    name: &'static str,
    start: Instant,
    finished: bool,
}
impl Operation {
    pub(crate) fn start(name: &'static str) -> Self {
        let id = recorder::next_id();
        record(id, name, "start", None, None);
        Self {
            id,
            name,
            start: Instant::now(),
            finished: false,
        }
    }
    pub(crate) fn end(mut self, result: &'static str) {
        self.finished = true;
        record(
            self.id,
            self.name,
            result,
            Some(millis(self.start.elapsed())),
            None,
        )
    }
}
impl Drop for Operation {
    fn drop(&mut self) {
        if !self.finished {
            record(
                self.id,
                self.name,
                "abandoned",
                Some(millis(self.start.elapsed())),
                None,
            )
        }
    }
}

pub fn network(kind: i32, metered: bool, validated: bool, api: u32) {
    let medium = match kind {
        0 => "offline",
        1 => "wifi",
        2 => "cellular",
        3 => "ethernet",
        4 => "lte",
        5 => "5g",
        _ => "unknown",
    };
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
    let fingerprint = (u64::from(api) << 32)
        | ((kind as u8 as u64) << 2)
        | ((metered as u64) << 1)
        | validated as u64;
    if LAST.swap(fingerprint, std::sync::atomic::Ordering::Relaxed) == fingerprint {
        return;
    }
    recorder::emit(Fact::Network {
        medium: code(medium),
        metered: (api != 0).then_some(metered),
        validated: (api != 0).then_some(validated),
        api,
    })
}
pub fn resource_interval() -> u32 {
    10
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
    recorder::emit(Fact::Resources {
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
}
pub(crate) use traffic::Monitor;

pub(crate) fn failure(error: &crate::actor::outcome::AttemptError) -> &'static str {
    use crate::actor::outcome::AttemptError::*;
    use crate::backend::BackendError;
    use crate::rollback::StepKind;
    match error {
        Cancelled => "cancelled",
        TimedOut => "timeout",
        Crashed { .. } => "crashed",
        PermissionDenied
        | ConsentUnavailable
        | Backend {
            error: BackendError::PermissionDenied { .. },
        } => "permission",
        Backend {
            error: BackendError::ConnectionRejected { .. },
        } => "connection_rejected",
        Backend {
            error: BackendError::EndpointUnavailable { .. },
        } => "endpoint_unavailable",
        NoConfig { .. } | InvalidConfig { .. } => "configuration",
        ResolveFailed { .. } => "resolve_failed",
        Platform {
            step: StepKind::Dns,
            ..
        } => "dns",
        Platform {
            step: StepKind::EndpointRoute | StepKind::Routes | StepKind::PolicyRouting,
            ..
        } => "routes",
        Platform { .. } | PlatformUnavailable { .. } => "platform",
        VerifyFailed => "verify",
        PeerStartFailed { .. } => "service",
        Backend { .. } => "failed",
    }
}
pub(crate) fn transition(old: &crate::actor::status::Status, new: &crate::actor::status::Status) {
    use crate::actor::status::{Status as S, UnwindReason::*};
    if let S::Unwinding { reason, .. } = new {
        if matches!(old,S::Unwinding{reason:r,..} if r==reason) {
            return;
        }
        note(
            "unwind",
            match reason {
                IntentDown => "intent_down",
                IntentChanged => "intent_changed",
                AttemptTimedOut => "attempt_timeout",
                NetworkLost => "network_lost",
                AttemptCrashed => "attempt_crashed",
                TunnelDied => "tunnel_died",
                PeerLost => "peer_lost",
                PeerSilent => "peer_silent",
                CarrierRecoveryFailed => "recovery_failed",
                Usurped => "usurped",
                ForeignTunnel => "foreign_tunnel",
                WrongProtocol => "wrong_protocol",
                CrashRecovery => "crash_recovery",
            },
        );
    } else if std::mem::discriminant(old) != std::mem::discriminant(new) {
        match new {
            S::Up(up) => scoped(up.epoch.0, "actor", "connected", up.protocol.as_str()),
            S::Recovering { up, .. } => {
                scoped(up.epoch.0, "actor", "recovering", up.protocol.as_str())
            }
            S::Connecting { cycle, .. } => scoped(
                cycle.epoch.0,
                "actor",
                "connecting",
                cycle.protocol().as_str(),
            ),
            S::Retrying { .. } => note("actor", "retrying"),
            S::Idle => note("actor", "idle"),
            _ => {}
        }
    }
}
#[cfg(unix)]
pub(crate) use archive::encoded_snapshot;
pub use archive::{Client, Entry, Overview};

#[cfg(target_os = "android")]
pub fn android_exit(at: u64, vpn: bool, reason: &'static str, status: i32) {
    recorder::previous_exit(at, vpn, reason, status)
}
#[cfg(target_os = "android")]
pub fn service_event(status: &'static str) {
    note("service", status)
}

#[cfg(unix)]
pub(crate) use recorder::cursor;
