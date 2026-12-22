use super::{
    recorder::{Frame, Snapshot},
    *,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

#[cfg(unix)]
pub(crate) async fn encoded_snapshot(
    since: Option<(u64, u64)>,
    events_only: bool,
) -> Result<String, String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    static BUSY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let guard = BUSY.try_acquire().map_err(|_| "busy")?;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let mut data = recorder::snapshot();
        if let Some((run, seq)) = since {
            data.frames.retain(|r| r.run == run && r.seq >= seq);
        }
        if events_only {
            data.frames
                .retain(|r| matches!(r.data, Fact::Event { .. } | Fact::Network { .. }));
            let discard = data.frames.len().saturating_sub(100);
            data.frames.drain(..discard);
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        serde_json::to_writer(&mut gz, &data).map_err(|e| e.to_string())?;
        let bytes = gz.finish().map_err(|e| e.to_string())?;
        if bytes.len() > 5_800_000 {
            return Err("history too large".into());
        }
        Ok(STANDARD.encode(bytes))
    })
    .await
    .map_err(|_| "history worker stopped")?
}
#[cfg(unix)]
fn decode(s: &str) -> Option<Snapshot> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::io::Read;
    let bytes = STANDARD.decode(s).ok()?;
    let mut buf = Vec::new();
    flate2::read::GzDecoder::new(bytes.as_slice())
        .take(20_000_001)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > 20_000_000 {
        return None;
    }
    serde_json::from_slice(&buf).ok()
}

#[derive(Default, Clone)]
pub struct Client {
    #[cfg(unix)]
    remote: Option<std::sync::Arc<crate::remote::RemoteActor>>,
}
#[derive(Serialize, Type)]
pub struct Entry {
    pub at: f64,
    pub source: Role,
    pub name: String,
    pub result: String,
    pub protocol: Option<String>,
    pub detail: Option<String>,
}
#[derive(Serialize, Type)]
pub struct Overview {
    pub events: Vec<Entry>,
    pub storage_failed: bool,
    pub incomplete: bool,
    pub service_missing: bool,
}

impl Client {
    #[cfg(unix)]
    pub fn remote(owner: std::sync::Arc<crate::remote::RemoteActor>) -> Self {
        Self {
            remote: Some(owner),
        }
    }
    pub async fn mark(&self) {
        #[cfg(unix)]
        if let Some(owner) = &self.remote
            && matches!(
                tokio::time::timeout(Duration::from_secs(2), owner.diagnostic_mark()).await,
                Ok(Ok(()))
            )
        {
            return;
        }

        note("mark", "user");
    }
    async fn read<T: Send + 'static>(
        &self,
        events_only: bool,
        f: impl FnOnce(Snapshot, bool) -> T + Send + 'static,
    ) -> Result<T, String> {
        static LOCK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let guard = LOCK.acquire().await.map_err(|_| "unavailable")?;
        #[cfg(unix)]
        let remote = if let Some(owner) = &self.remote {
            Some(
                tokio::time::timeout(
                    Duration::from_secs(7),
                    owner.diagnostic_snapshot(events_only),
                )
                .await
                .ok()
                .and_then(Result::ok),
            )
        } else {
            None
        };
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            #[allow(unused_mut)]
            let mut local = recorder::snapshot();
            if events_only {
                local
                    .frames
                    .retain(|r| matches!(r.data, Fact::Event { .. } | Fact::Network { .. }));
            }
            #[allow(unused_mut)]
            let mut missing = false;
            #[cfg(unix)]
            if let Some(result) = remote {
                if let Some(other) = result.as_deref().and_then(decode) {
                    local.frames.extend(other.frames);
                    local.missed = local.missed.saturating_add(other.missed);
                    local.malformed = local.malformed.saturating_add(other.malformed);
                    local.storage_failed |= other.storage_failed;
                    local.truncated |= other.truncated;
                    local.normalize();
                } else {
                    missing = true;
                    #[cfg(target_os = "android")]
                    recorder::previous_service(&mut local);
                }
            }
            f(local, missing)
        })
        .await
        .map_err(|_| "diagnostics worker stopped".into())
    }
    pub async fn overview(&self) -> Result<Overview, String> {
        self.read(true, |s, missing| Overview {
            events: s
                .frames
                .iter()
                .rev()
                .filter_map(|r| match r.data {
                    Fact::Event {
                        name,
                        result,
                        carrier,
                        id,
                        duration_ms,
                    } => Some(Entry {
                        at: r.at as f64,
                        source: r.source,
                        name: name.0.into(),
                        result: result.0.into(),
                        protocol: carrier.map(|p| p.0.into()),
                        detail: match result.0 {
                            "signal" | "panic" => Some(id.to_string()),
                            _ => duration_ms.map(|ms| format!("{ms} ms")),
                        },
                    }),
                    Fact::Network { medium, .. } => Some(Entry {
                        at: r.at as f64,
                        source: r.source,
                        name: "network".into(),
                        result: medium.0.into(),
                        protocol: None,
                        detail: None,
                    }),
                    _ => None,
                })
                .take(100)
                .collect(),
            storage_failed: s.storage_failed,
            incomplete: s.missed != 0 || s.malformed != 0 || s.truncated,
            service_missing: missing,
        })
        .await
    }
    pub async fn export(&self, version: &'static str) -> Result<Vec<u8>, String> {
        self.export_with_logs(version, None).await
    }
    pub async fn export_with_logs(
        &self,
        version: &'static str,
        raw_logs: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, String> {
        self.read(false, move |s, missing| {
            build(s, missing, version, raw_logs)
        })
        .await?
        .map_err(|e| e.to_string())
    }
}

fn percentile(values: &[u64], p: usize) -> Option<u64> {
    values
        .get((values.len() * p).div_ceil(100).saturating_sub(1))
        .copied()
}

#[derive(Clone, Copy)]
struct Counter {
    at: u64,
    elapsed: u64,
    tx: u64,
    rx: u64,
    rtt: Option<u64>,
    loss: Option<u64>,
    receive_drops: Option<[u64; 3]>,
}
fn point(row: &Frame, prev: &mut BTreeMap<(u64, u64), Counter>, start: u64) -> Option<Value> {
    let (id, carrier, tx, rx, mtu, wire) = match row.data {
        Fact::Traffic {
            id,
            carrier,
            tx,
            rx,
            ..
        } if carrier.0 != "foldfin" => (id, carrier, tx, rx, None, None),
        Fact::Transport {
            id,
            carrier,
            tx,
            rx,
            mtu_drops,
            wire,
            ..
        } => (id, carrier, tx, rx, Some(mtu_drops), wire),
        _ => return None,
    };
    let current = Counter {
        at: row.at,
        elapsed: row.elapsed_ms,
        tx,
        rx,
        rtt: wire.map(|w| w.rtt_us),
        loss: wire.map(|w| w.losses()),
        receive_drops: wire.and_then(|w| w.local_drops()),
    };
    let mut speed = None;
    let mut lost = None;
    let mut dropped = [None; 3];
    if let Some(last) = prev.insert((row.run, id), current)
        && let Some(interval) = row.elapsed_ms.checked_sub(last.elapsed)
        && (1..=3000).contains(&interval)
        && row.at.saturating_sub(last.at) <= 3000
        && tx >= last.tx
        && rx >= last.rx
    {
        speed = Some([
            (tx - last.tx).saturating_mul(8) / interval,
            (rx - last.rx).saturating_mul(8) / interval,
        ]);
        if let Some((a, b)) = current.receive_drops.zip(last.receive_drops) {
            dropped = std::array::from_fn(|i| a[i].checked_sub(b[i]));
        }
        lost = current
            .loss
            .zip(last.loss)
            .and_then(|(a, b)| a.checked_sub(b));
    }
    Some(json!([
        row.at - start,
        carrier,
        speed.map(|v| v[0]),
        speed.map(|v| v[1]),
        current.rtt.map(|r| r as f64 / 1000.),
        lost,
        wire.map(|w| w.queued),
        mtu,
        tx,
        rx,
        id,
        dropped[0],
        dropped[1],
        dropped[2]
    ]))
}

fn build(s: Snapshot, missing: bool, app: &str, raw_logs: Option<Vec<u8>>) -> io::Result<Vec<u8>> {
    let start = s.frames.first().map_or_else(recorder::utc, |r| r.at);
    let end = s.frames.last().map_or(start, |r| r.at);
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let mut append = |name: &str, body: &[u8]| -> io::Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o600);
        header.set_size(body.len() as u64);
        header.set_cksum();
        builder.append_data(&mut header, name, body)
    };
    let mut profiles = Vec::new();
    let mut events = Vec::new();
    let mut resources = Vec::new();
    let mut chart = Vec::new();
    let mut rtt = Vec::new();
    let mut counters = BTreeMap::new();
    let mut opened = BTreeSet::new();
    let mut closed = BTreeSet::new();
    let (mut completed, mut failed, mut pauses, mut android) = (0, 0, 0, None);
    let mut all = Vec::new();
    for frame in &s.frames {
        serde_json::to_writer(&mut all, frame)?;
        all.push(b'\n');
        let ms = frame.at - start;
        match frame.data {
            Fact::Event {
                name, result, id, ..
            } => {
                if name.0 == "recovery" {
                    if result.0 == "start" {
                        opened.insert((frame.run, id));
                    } else if result.0 != "abandoned" {
                        closed.insert((frame.run, id));
                        if result.0 == "ok" {
                            completed += 1
                        } else {
                            failed += 1
                        }
                    }
                }
                if name.0 == "rx_silence" && result.0 == "observed" {
                    pauses += 1;
                }
                let mut v = serde_json::to_value(frame)?;
                v["ms"] = json!(ms);
                events.push(v);
            }
            Fact::Network { medium, api, .. } => {
                if api > 0 {
                    android = Some(api);
                }
                events
                    .push(json!({"ms":ms,"source":frame.source,"name":"network","result":medium}));
            }
            Fact::Profile { .. } | Fact::Resources { .. } => {
                let mut v = serde_json::to_value(frame)?;
                v["ms"] = json!(ms);
                if matches!(frame.data, Fact::Profile { .. }) {
                    profiles.push(v)
                } else {
                    resources.push(v)
                }
            }
            _ => {
                if let Fact::Transport { wire: Some(w), .. } = frame.data {
                    rtt.push(w.rtt_us);
                }
                if let Some(v) = point(frame, &mut counters, start) {
                    chart.push(v);
                }
            }
        }
    }
    rtt.sort_unstable();
    let summary = json!({
        "samples":chart.len(), "events":events.len(),
        "rtt_p50_us":percentile(&rtt,50), "rtt_p95_us":percentile(&rtt,95),
        "pauses":pauses, "recovery_started":opened.len(), "recovered":completed,
        "recovery_unsuccessful":failed, "recovery_without_result":opened.difference(&closed).count()
    });
    let manifest = json!({
        "schema":2, "includes_text_logs":raw_logs.is_some(),
        "app_version":app,"foldfin_revision":env!("FOLDFIN_REV"),"platform":std::env::consts::OS,"arch":std::env::consts::ARCH,"android_api":android,
        "exported_utc":chrono::Utc::now().to_rfc3339(),"first_utc_ms":start,"snapshot_ms":end-start,
        "skipped":s.missed,"malformed":s.malformed,"storage_failed":s.storage_failed,"service_missing":missing,"truncated":s.truncated,
        "profiles":profiles,"time":"at = unix ms. elapsed_ms monotonic per run. UI and owner clocks are approximate. A missing tail is possible after exit.",
        "local_drops":["invalid","queue_full","stale"],
        "units":"Traffic = engine counters. Foldfin transport = IP payload and optional wire metrics. H2 retransmissions and H3 locally sent packet losses differ."});
    append("manifest.json", &serde_json::to_vec_pretty(&manifest)?)?;
    append("summary.json", &serde_json::to_vec_pretty(&summary)?)?;
    append("history.jsonl", &all)?;
    if let Some(logs) = raw_logs {
        append("sensitive-logs.tar.gz", &logs)?;
    }
    let data = json!({"summary":summary,"manifest":manifest,"events":events,"resources":resources,"chart":chart});
    let html =
        include_str!("report.html").replace("/*DATA*/", &data.to_string().replace('<', "\\u003c"));
    append("report.html", html.as_bytes())?;
    builder.into_inner()?.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    fn unpack(bytes: &[u8]) -> BTreeMap<String, String> {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        archive
            .entries()
            .unwrap()
            .map(|e| {
                let mut f = e.unwrap();
                let mut body = String::new();
                f.read_to_string(&mut body).unwrap();
                (f.path().unwrap().to_string_lossy().into_owned(), body)
            })
            .collect()
    }

    fn event(run: u64, seq: u64, id: u64, name: &'static str, result: &'static str) -> Frame {
        Frame {
            run,
            seq,
            at: seq * 1000,
            elapsed_ms: seq * 1000,
            source: Role::Vpn,
            pinned: false,
            data: Fact::Event {
                name: code(name),
                result: code(result),
                id,
                duration_ms: None,
                carrier: None,
            },
        }
    }
    #[test]
    fn missing_outcome_is_not_success_and_never_joins_across_processes() {
        let mut s = Snapshot::default();
        s.frames.extend([
            event(1, 1, 15, "carrier_lost", "lost"),
            event(1, 2, 34, "recovery", "start"),
            event(1, 3, 15, "ended", "stop"),
            event(2, 4, 34, "recovery", "start"),
            event(2, 5, 34, "recovery", "ok"),
            event(2, 6, 35, "recovery", "start"),
            event(2, 7, 35, "recovery", "connection_rejected"),
            event(2, 8, 36, "candidate", "ok"),
            event(2, 9, 36, "connect_ip", "ok"),
            event(2, 10, 36, "secret.example", "token/PRIVATE"),
        ]);
        let files = unpack(&build(s, true, "test", None).unwrap());
        assert_eq!(files.len(), 4);
        let summary: Value = serde_json::from_str(&files["summary.json"]).unwrap();
        assert_eq!(summary["recovery_started"], 3);
        assert_eq!(summary["recovery_without_result"], 1);
        assert_eq!(summary["recovery_unsuccessful"], 1);
        assert_eq!(summary["recovered"], 1);
        assert!(!files["history.jsonl"].contains("only_h2"));
        assert!(!files["report.html"].contains("/*DATA*/"));
        assert!(files["report.html"].contains("default-src 'none'"));
        assert!(
            files
                .values()
                .all(|f| !f.contains("secret.example") && !f.contains("PRIVATE"))
        );
        assert!(files["manifest.json"].contains("\"service_missing\": true"));
    }

    #[test]
    fn typed_foldfin_metrics_and_generic_events_share_the_archive() {
        use foldfin::transport::{TransportDetail, TransportStats};
        let mut s = Snapshot::default();
        for i in 1..=20 {
            let mut f = event(3, i, 2, "attached", "ok");
            let h2 = i > 10;
            let t = TransportStats {
                connection: 1,
                rtt_us: 220_000,
                min_rtt_us: 200_000,
                cwnd_bytes: 8192,
                path_mtu: 1400,
                queued_bytes: 0,
                tx_bytes: 10 * i,
                rx_bytes: 200 * i,
                queue: Default::default(),
                detail: if h2 {
                    TransportDetail::H2 {
                        acked_bytes: i,
                        rtt_var_us: 3000,
                        retransmissions: 2,
                        unacked_segments: 5,
                    }
                } else {
                    TransportDetail::H3 {
                        congestion: foldfin::transport::Congestion::Cubic,
                        lost_packets: 1,
                        sent_packets: i,
                        congestion_events: 1,
                        black_holes: 0,
                    }
                },
            };
            f.data = Fact::Transport {
                id: if h2 { 2 } else { 1 },
                carrier: code(if h2 { "H2" } else { "H3" }),
                tx: 1000 * i,
                rx: 12000 * i,
                tx_packets: i,
                rx_packets: 10 * i,
                mtu_drops: 0,
                last_rx_age_ms: Some(100),
                wire: Some(t.into()),
            };
            s.frames.push(f);
        }
        s.frames
            .push(event(3, 10, 1, "carrier_lost", "control_stream_ended"));
        s.frames.push(event(3, 11, 11, "recovery", "start"));
        s.frames.push(event(3, 12, 11, "recovery", "ok"));
        s.frames.push(event(4, 14, 1, "mark", "user"));
        let json = serde_json::to_vec(&s).unwrap();
        let mut decoded: Snapshot = serde_json::from_slice(&json).unwrap();
        decoded.normalize();
        let bytes = build(decoded, false, "test", None).unwrap();
        let files = unpack(&bytes);
        assert!(files["history.jsonl"].contains("retransmits"));
        assert!(files["history.jsonl"].contains("black_holes"));
        assert!(files["history.jsonl"].contains("local_drops"));
        assert!(files["history.jsonl"].contains("control_stream_ended"));
        assert!(files["report.html"].contains("H2"));
        assert!(!files.contains_key("sensitive-logs.tar.gz"));
    }
    #[test]
    fn local_h3_drops_have_independent_deltas_and_unknown_legacy_samples() {
        let wire_json = json!({"rtt_us":3000,"min_rtt_us":500,"cwnd":8192,"mtu":1400,"queued":0,
            "tx":1000,"rx":800,"pacing_kbps":null,"submissions":12,"submit_wait_us":0,"max_submit_wait_us":0,
            "scheduled":0,"flow_wait_us":0,"flow_drops":0,
            "detail":{"protocol":"H3","cc":"cubic","lost":9,"sent":100,"congestion_events":1,"black_holes":0}});
        let mut prev = BTreeMap::new();
        let mut next = |seq, values: Option<[u64; 3]>| {
            let mut json = wire_json.clone();
            if let Some(v) = values {
                json["detail"]["local_drops"] = json!(v);
            }
            let mut sample = event(1, seq, 2, "attached", "ok");
            sample.data = Fact::Transport {
                id: 2,
                carrier: code("H3"),
                tx: 5,
                rx: 10,
                tx_packets: 1,
                rx_packets: 1,
                mtu_drops: 0,
                last_rx_age_ms: None,
                wire: Some(serde_json::from_value(json).unwrap()),
            };
            point(&sample, &mut prev, 0).unwrap()
        };
        assert!(next(1, None)[11].is_null());
        assert!(next(2, Some([1, 2, 3]))[12].is_null());
        let row = next(3, Some([2, 6, 10]));
        assert_eq!(
            (
                row[5].as_u64(),
                row[11].as_u64(),
                row[12].as_u64(),
                row[13].as_u64()
            ),
            (Some(0), Some(1), Some(4), Some(7))
        );
        assert!(next(4, Some([0, 0, 0]))[13].is_null());
    }
    #[test]
    fn rate_does_not_cross_sleep_restart_or_counter_reset() {
        let mut last = BTreeMap::new();
        let mut sample = |run, at, tx| {
            let mut r = event(run, at, 1, "actor", "idle");
            r.data = Fact::Traffic {
                id: 2,
                carrier: code("wireguard"),
                tx,
                rx: 10,
                last_rx_age_ms: None,
                handshake_age_ms: None,
            };
            point(&r, &mut last, 0).unwrap()[2].clone()
        };
        assert!(sample(1, 1, 10).is_null());
        assert_eq!(sample(1, 2, 1010), 8);
        assert!(sample(1, 3, 1).is_null());
        assert!(sample(1, 40, 2000).is_null());
        assert!(sample(2, 41, 3000).is_null());
    }
}
