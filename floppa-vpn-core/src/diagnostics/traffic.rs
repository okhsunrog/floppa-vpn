use super::*;
use crate::actor::world::{Observation, WorldView};
use crate::protocol::Protocol;

#[derive(Default)]
pub(crate) struct Monitor {
    session: Option<(Protocol, Option<u64>, u64)>,
    prev: Option<(u64, u64, Instant)>,
    pending: Option<Instant>,
    silent: bool,
    handshake_age_ms: Option<u64>,
    unreachable: bool,
    #[cfg(target_os = "linux")]
    resources_at: Option<Instant>,
}
impl Monitor {
    pub fn observe(&mut self, obs: &Observation) {
        let WorldView::Reachable(view) = &obs.view else {
            if !self.unreachable {
                note("owner", "unreachable");
                self.unreachable = true;
            }
            self.reset();
            return;
        };
        if self.unreachable {
            note("owner", "restored");
            self.unreachable = false;
        }
        let Some(running) = view.running.as_ref() else {
            self.reset();
            return;
        };
        let Some(stats) = view.raw_stats else {
            if self.prev.is_some() {
                note("transport", "missing");
            }
            self.reset();
            return;
        };
        let (p, g) = (running.protocol, running.generation);
        if !matches!(self.session,Some((prev,generation,_)) if (prev,generation)==(p,g)) {
            self.reset();
            self.session = Some((p, g, recorder::next_id()));
        }
        let now = obs.observed_at;
        #[cfg(target_os = "linux")]
        if self.resources_at.is_none_or(|t| {
            now.saturating_duration_since(t) >= Duration::from_secs(resource_interval().into())
        }) {
            self.resources_at = Some(now);
            tokio::task::spawn_blocking(linux_sample);
        }
        self.handshake_age_ms = stats.handshake_age.map(millis);
        self.sample(now, stats.tx_bytes, stats.rx_bytes, view.last_packet_secs);
    }
    fn reset(&mut self) {
        self.session = None;
        self.prev = None;
        self.pending = None;
        self.silent = false;
    }
    fn sample(&mut self, now: Instant, tx: u64, rx: u64, age: Option<i64>) {
        let Some((p, g, mut id)) = self.session else {
            return;
        };
        let kind = p.as_str();
        if let Some((a, b, t)) = self.prev {
            if tx < a || rx < b || now.saturating_duration_since(t) > Duration::from_secs(3) {
                scoped(
                    id,
                    "transport",
                    if tx < a || rx < b {
                        "counter_reset"
                    } else {
                        "gap"
                    },
                    kind,
                );
                self.pending = None;
                self.silent = false;
                id = recorder::next_id();
                self.session = Some((p, g, id));
            } else if rx > b {
                if self.silent
                    && let Some(start) = self.pending
                {
                    record(
                        id,
                        "rx_silence",
                        "resumed",
                        Some(millis(now.saturating_duration_since(start))),
                        Some(kind),
                    );
                }
                self.pending = None;
                self.silent = false;
            } else if tx > a {
                let since = *self.pending.get_or_insert(t);
                let pause = now.saturating_duration_since(since);
                if !self.silent && pause >= Duration::from_secs(2) {
                    self.silent = true;
                    record(
                        id,
                        "rx_silence",
                        "observed",
                        Some(millis(pause)),
                        Some(kind),
                    );
                }
            } else if !self.silent {
                self.pending = None;
            }
        }
        self.prev = Some((tx, rx, now));
        recorder::emit(Fact::Traffic {
            handshake_age_ms: self.handshake_age_ms,
            id,
            carrier: code(kind),
            tx,
            rx,
            last_rx_age_ms: age
                .and_then(|v| u64::try_from(v).ok())
                .map(|v| v.saturating_mul(1000)),
        });
    }
}

#[cfg(target_os = "linux")]
fn linux_sample() {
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
    let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime initializes the whole record on success.
    if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, ts.as_mut_ptr()) } == 0 {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_way_pause_and_resumption_without_disconnect_on_each_engine() {
        for protocol in Protocol::ALL {
            let mut m = Monitor {
                session: Some((protocol, None, 23)),
                ..Default::default()
            };
            let base = Instant::now();
            let mut send = |s, tx, rx| {
                m.sample(base + Duration::from_secs(s), tx, rx, None);
                m.silent
            };
            assert!(!send(0, 1, 5));
            assert!(!send(1, 2, 5));
            assert!(send(2, 3, 5));
            assert!(send(3, 4, 5));
            assert!(!send(4, 4, 30));
            assert!(!send(5, 4, 30));
            assert!(!send(6, 4, 30));
        }
    }

    #[test]
    fn sleep_and_counter_resets_break_deltas_and_do_not_create_stalls() {
        let mut m = Monitor {
            session: Some((Protocol::Vless, Some(1), 12)),
            ..Default::default()
        };
        let t = Instant::now();
        for (second, tx) in [(0, 0), (1, 1), (2, 0), (3, 1), (20, 2), (21, 3)] {
            m.sample(t + Duration::from_secs(second), tx, 0, None);
            assert!(!m.silent);
        }
        assert_ne!(m.session.unwrap().2, 12);
    }
}
