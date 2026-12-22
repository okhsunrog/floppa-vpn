//! Foldfin supplies measurements through the same sink as every other backend.
use super::*;
use crate::foldfin_config::FoldfinVpnConfig;
use foldfin::{
    auto::{Observation, Protocol},
    stats::PayloadReader,
    transport::{Congestion, TransportConfig, TransportDetail, TransportStats},
};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) struct Wire {
    pub rtt_us: u64,
    min_rtt_us: u64,
    cwnd: u64,
    mtu: u64,
    pub queued: u64,
    tx: u64,
    rx: u64,
    pacing_kbps: Option<std::num::NonZeroU64>,
    submissions: u64,
    submit_wait_us: u64,
    max_submit_wait_us: u64,
    scheduled: u64,
    flow_wait_us: u64,
    flow_drops: u64,
    pub detail: Detail,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "protocol")]
pub(super) enum Detail {
    H2 {
        acked: u64,
        rtt_var_us: u64,
        retransmits: u64,
        unacked_segments: u64,
    },
    H3 {
        cc: Code,
        lost: u64,
        sent: u64,
        congestion_events: u64,
        black_holes: u64,
        // Schema 2 archives written before the upgrade have no local counters.
        #[serde(default)]
        local_drops: Option<[u64; 3]>,
    },
}
impl Wire {
    pub(super) fn local_drops(self) -> Option<[u64; 3]> {
        match self.detail {
            Detail::H2 { .. } => None,
            Detail::H3 { local_drops, .. } => local_drops,
        }
    }
    pub(super) fn losses(self) -> u64 {
        match self.detail {
            Detail::H2 { retransmits, .. } => retransmits,
            Detail::H3 { lost, .. } => lost,
        }
    }
}
impl From<TransportStats> for Wire {
    fn from(t: TransportStats) -> Self {
        let q = t.queue;
        let detail = match t.detail {
            TransportDetail::H2 {
                acked_bytes,
                rtt_var_us,
                retransmissions,
                unacked_segments,
            } => Detail::H2 {
                acked: acked_bytes,
                rtt_var_us: rtt_var_us.into(),
                retransmits: retransmissions.into(),
                unacked_segments: unacked_segments.into(),
            },
            TransportDetail::H3 {
                congestion,
                lost_packets,
                sent_packets,
                congestion_events,
                black_holes,
            } => Detail::H3 {
                cc: code(match congestion {
                    Congestion::Cubic => "cubic",
                    Congestion::Bbr => "bbr",
                }),
                lost: lost_packets,
                sent: sent_packets,
                congestion_events,
                black_holes,
                local_drops: Some([q.h3_invalid_drops, q.h3_queue_drops, q.h3_stale_drops]),
            },
        };
        Self {
            rtt_us: t.rtt_us,
            min_rtt_us: t.min_rtt_us,
            cwnd: t.cwnd_bytes,
            mtu: t.path_mtu.into(),
            queued: t.queued_bytes,
            tx: t.tx_bytes,
            rx: t.rx_bytes,
            pacing_kbps: q.pacing_kbps.and_then(std::num::NonZeroU64::new),
            submissions: q.submissions,
            submit_wait_us: q.submission_wait_us,
            max_submit_wait_us: q.max_submission_wait_us,
            scheduled: q.scheduled_packets,
            flow_wait_us: q.flow_wait_us,
            flow_drops: q.flow_drops,
            detail,
        }
    }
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
        ControlClosed => "control_stream_ended",
        PeerCancelled => "peer_cancelled",
        DeviceClosed => "packet_device_closed",
        Rejected(409) => "slot_busy",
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
    reader: OnceLock<(Protocol, PayloadReader)>,
    loss_recorded: AtomicBool,
    first: AtomicBool,
    last_sample: AtomicU64,
    finished: AtomicBool,
    // Only the observations received by this invocation can explain its choice.
    candidates: OnceLock<(bool, bool)>,
    attempted: AtomicBool,
}
impl Attempt {
    pub fn begin(config: &FoldfinVpnConfig, v6: bool) -> Arc<Self> {
        let id = recorder::next_id();
        let region = match config.endpoint().split(':').next().unwrap_or_default() {
            "dal.okhsunrog.dev" => "dallas",
            "eu.okhsunrog.dev" => "europe",
            "sg.okhsunrog.dev" => "singapore",
            "msk.okhsunrog.ru" => "moscow",
            _ => "other",
        };
        use crate::foldfin_config::TransportPolicy::*;
        recorder::emit(Fact::Profile {
            id,
            region: code(region),
            ip_version: if v6 { 6 } else { 4 },
            tuning: config.tuning(),
            policy: code(match config.transport() {
                Auto => "auto",
                H2Only => "h2_only",
                H3Only => "h3_only",
            }),
        });
        record(id, "attempt", "start", None, Some("foldfin"));
        Arc::new(Self {
            id,
            started: Instant::now(),
            reader: OnceLock::new(),
            loss_recorded: false.into(),
            first: false.into(),
            last_sample: 0.into(),
            finished: false.into(),
            candidates: OnceLock::new(),
            attempted: false.into(),
        })
    }
    pub fn record(
        &self,
        name: &'static str,
        outcome: &'static str,
        elapsed: Duration,
        kind: Option<Protocol>,
    ) {
        record(
            self.id,
            name,
            outcome,
            Some(millis(elapsed)),
            kind.map(label),
        )
    }
    pub fn observe(&self, ev: Observation) {
        match ev {
            Observation::Candidates { h2, h3, preferred } => {
                if let Some(pref) = preferred {
                    self.record("auto", "cooldown", Duration::ZERO, Some(pref))
                } else {
                    let _ = self.candidates.set((h2.is_some(), h3.is_some()));
                    for (p, delay) in [(Protocol::H2, h2), (Protocol::H3, h3)] {
                        record(
                            self.id,
                            "candidate",
                            if delay.is_some() { "ok" } else { "unavailable" },
                            delay.map(millis),
                            Some(label(p)),
                        )
                    }
                }
            }
            Observation::ConnectIp {
                protocol,
                elapsed,
                success,
            } => {
                if !self.attempted.swap(true, Ordering::Relaxed)
                    && let Some(pair) = self.candidates.get()
                {
                    let reason = match (pair, protocol) {
                        ((true, true), Protocol::H2) => "h2_faster",
                        ((true, true), Protocol::H3) => "h3_preferred",
                        ((true, false), Protocol::H2) => "only_h2",
                        ((false, true), Protocol::H3) => "only_h3",
                        _ => "unknown",
                    };
                    record(self.id, "auto", reason, None, Some(label(protocol)));
                }
                self.record(
                    "connect_ip",
                    if success { "ok" } else { "failed" },
                    elapsed,
                    Some(protocol),
                );
            }
        }
    }
    pub fn ready(&self, kind: Protocol, reader: Option<PayloadReader>) {
        if let Some(reader) = reader {
            let _ = self.reader.set((kind, reader));
        }
        self.record("attached", "ok", self.started.elapsed(), Some(kind));
        self.poll(None);
    }
    pub fn lost(&self, reason: &'static str) {
        if !self.loss_recorded.swap(true, Ordering::Relaxed) {
            if let Some((kind, reader)) = self.reader.get()
                && let Some(age) = reader.snapshot().since_last_rx_payload
            {
                self.record("rx_silence", "observed", age, Some(*kind));
            }
            self.record(
                "carrier_lost",
                reason,
                self.started.elapsed(),
                self.reader.get().map(|p| p.0),
            )
        }
    }
    pub fn install(self: &Arc<Self>, kind: Protocol, policy: &mut TransportConfig) {
        let this = self.clone();
        policy.on_sample = Some(Arc::new(move |stats| {
            if this.reader.get().is_some_and(|(k, _)| *k == kind) {
                this.poll(Some(stats));
            }
        }));
    }
    pub fn poll(&self, sample: Option<TransportStats>) {
        if !self.finished.load(Ordering::Acquire) {
            self.snapshot(sample, false);
        }
    }
    fn snapshot(&self, sample: Option<TransportStats>, force: bool) {
        let Some((kind, r)) = self.reader.get() else {
            return;
        };
        let elapsed = millis(self.started.elapsed());
        if !force
            && sample.is_none()
            && elapsed.saturating_sub(self.last_sample.load(Ordering::Relaxed)) < 1200
        {
            return;
        }
        self.last_sample.store(elapsed, Ordering::Relaxed);
        let s = r.snapshot();
        if let Some(first) = r.first_rx_after()
            && !self.first.swap(true, Ordering::Relaxed)
        {
            self.record(
                "first_rx",
                "ok",
                self.started.elapsed().saturating_sub(s.uptime) + first,
                Some(*kind),
            );
        }
        let (tx_packets, rx_packets) = r.packets();
        recorder::emit(Fact::Transport {
            id: self.id,
            carrier: code(label(*kind)),
            tx: s.tx_bytes,
            rx: s.rx_bytes,
            tx_packets,
            rx_packets,
            mtu_drops: s.mtu_drops,
            last_rx_age_ms: s.since_last_rx_payload.map(millis),
            wire: sample.map(Wire::from),
        });
    }
    pub fn finish(&self, outcome: &'static str) {
        self.finished.store(true, Ordering::Release);
        self.snapshot(None, true);
        self.record(
            "ended",
            outcome,
            self.started.elapsed(),
            self.reader.get().map(|p| p.0),
        )
    }
}
