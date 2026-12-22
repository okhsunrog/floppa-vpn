use super::*;
use foldfin::transport::TransportDetail;
use serde_json::{Value, json};
use std::io;

fn append(
    b: &mut tar::Builder<flate2::write::GzEncoder<Vec<u8>>>,
    name: &str,
    bytes: &[u8],
) -> io::Result<()> {
    let mut hdr = tar::Header::new_gnu();
    hdr.set_mode(0o600);
    hdr.set_size(bytes.len() as u64);
    hdr.set_cksum();
    b.append_data(&mut hdr, name, bytes)
}
fn lines<T: Serialize>(items: &VecDeque<T>) -> io::Result<Vec<u8>> {
    let mut v = Vec::new();
    for item in items {
        serde_json::to_writer(&mut v, item)?;
        v.push(b'\n');
    }
    Ok(v)
}
fn wire(t: &TransportStats) -> Value {
    let detail = match t.detail {
        TransportDetail::H2 {
            acked_bytes,
            rtt_var_us,
            retransmissions,
            unacked_segments,
        } => {
            json!({"acked":acked_bytes,"rtt_var_us":rtt_var_us,"retransmits":retransmissions,"unacked_segments":unacked_segments})
        }
        TransportDetail::H3 {
            congestion,
            lost_packets,
            sent_packets,
            congestion_events,
            black_holes,
        } => {
            json!({"cc":format!("{congestion:?}"),"lost":lost_packets,"sent":sent_packets,"congestion_events":congestion_events,"black_holes":black_holes})
        }
    };
    let q = t.queue;
    json!({"rtt_us":t.rtt_us,"min_rtt_us":t.min_rtt_us,"cwnd":t.cwnd_bytes,"mtu":t.path_mtu,"queued":t.queued_bytes,"tx":t.tx_bytes,"rx":t.rx_bytes,"pacing_kbps":q.pacing_kbps,"submissions":q.submissions,"submit_wait_us":q.submission_wait_us,"max_submit_wait_us":q.max_submission_wait_us,"scheduled":q.scheduled_packets,"flow_wait_us":q.flow_wait_us,"flow_drops":q.flow_drops,"detail":detail})
}
fn percentile(v: &[u64], p: usize) -> Option<u64> {
    v.get((v.len() * p).div_ceil(100).saturating_sub(1))
        .copied()
}
fn build(h: History, skipped: u64, app: &str, at: u64) -> io::Result<Vec<u8>> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let manifest = json!({"schema":1,"exported_utc":chrono::Utc::now().to_rfc3339(),"app_version":app,"foldfin_revision":env!("FOLDFIN_REV"),"platform":std::env::consts::OS,"arch":std::env::consts::ARCH,"android_api":h.android_api,"mode":h.mode,"window_ms":h.mode.window(),"snapshot_ms":at,"evictions":h.evicted,"skipped_samples":skipped,"profiles":h.profiles,"latest_network":h.latest_network,"time":"monotonic ms since recorder start","units":"payload IP bytes, H2 TCP bytes incl retransmissions / PMTU, H3 UDP bytes / max UDP payload. Counters restart on each attachment. Charge is device-wide. Context switches count the main thread, not CPU wakeups."});
    let mut rtts = Vec::new();
    let mut chart = Vec::new();
    let mut timeline = h.events.clone();
    // A timeout does not tell us whether a packet reached the other host.
    // A successful CONNECT-IP or an explicit rejection is stronger evidence.
    for profile in &h.profiles {
        let events = || h.events.iter().filter(|e| e.id == profile.id);
        let probe = |kind: &str| {
            events().find(|e| e.name == "candidate" && e.carrier == Some(kind) && e.result == "ok")
        };
        let first = events().find(|e| e.name == "connect_ip");
        if profile.policy == "auto"
            && let Some(e) = first
            && !events().any(|x| x.name == "auto")
        {
            let decision = match (probe("H2"), probe("H3"), e.carrier) {
                (Some(_), Some(_), Some("H2")) => "h2_faster",
                (Some(_), Some(_), _) => "h3_preferred",
                (Some(_), None, _) => "only_h2",
                (None, Some(_), _) => "only_h3",
                _ => "unknown",
            };
            timeline.push_back(Event {
                ms: e.ms.saturating_sub(e.duration_ms.unwrap_or(0)),
                name: "auto",
                result: decision,
                duration_ms: None,
                ..*e
            });
        }
    }
    let mut last_first_rx = None;
    let mut last_id = None;
    let mut delivery = Vec::new();
    let mut transport = Vec::new();
    let mut prev: Option<Sample> = None;
    let mut stalls = Vec::new();
    let mut pending = None;
    let mut stall = false;
    let mut last_wire: Option<(u64, TransportStats)> = None;
    let mut jitter = Vec::new();
    for sample in &h.samples {
        let p = sample.data;
        if let Some(elapsed) = p.first_rx_ms
            && last_first_rx != Some(p.id)
        {
            last_first_rx = Some(p.id);
            if let Some(profile) = h.profiles.iter().find(|pr| pr.id == p.id) {
                let stamp = profile.ms.saturating_add(elapsed);
                if stamp >= at.saturating_sub(h.mode.window()) {
                    timeline.push_back(Event {
                        ms: stamp,
                        id: p.id,
                        name: "first_rx",
                        result: "ok",
                        duration_ms: Some(elapsed),
                        carrier: Some(p.carrier),
                    });
                }
            }
        }
        if last_id == Some(p.id) {
            delivery.pop();
        }
        last_id = Some(p.id);
        delivery.push(p);
        let mut val = serde_json::to_value(p)?;
        let mut speed = None;
        let mut loss = None;
        if let Some(old) = prev.filter(|o| o.data.id == p.id && p.ms > o.data.ms) {
            let elapsed = p.ms - old.data.ms;
            val["interval_ms"] = json!(elapsed);
            let tx = p.tx.saturating_sub(old.data.tx);
            let rx = p.rx.saturating_sub(old.data.rx);
            speed = Some([
                tx.saturating_mul(8) / elapsed,
                rx.saturating_mul(8) / elapsed,
            ]);
            if rx > 0 || tx == 0 || elapsed > 10000 {
                pending = None;
                stall = false;
            } else {
                let since = *pending.get_or_insert(old.data.ms);
                if p.ms - since >= 5000 && !stall {
                    stalls.push(json!({"ms":p.ms,"id":p.id,"since_ms":since,"tx":p.tx,"rx":p.rx}));
                    stall = true;
                }
            }
        } else {
            pending = None;
            stall = false;
        }
        if let Some(t) = sample.transport {
            val["wire"] = wire(&t);
            rtts.push(t.rtt_us);
            if let Some((_, old)) = last_wire.filter(|(id, _)| *id == p.id) {
                val["transport_delta_bytes"] = json!([
                    t.tx_bytes.saturating_sub(old.tx_bytes),
                    t.rx_bytes.saturating_sub(old.rx_bytes)
                ]);
                let delta = t.rtt_us.abs_diff(old.rtt_us);
                jitter.push(delta);
                val["rtt_change_us"] = json!(delta);
                loss = match (old.detail, t.detail) {
                    (
                        TransportDetail::H2 {
                            retransmissions: a, ..
                        },
                        TransportDetail::H2 {
                            retransmissions: b, ..
                        },
                    ) => Some(u64::from(b.saturating_sub(a))),
                    (
                        TransportDetail::H3 {
                            lost_packets: a, ..
                        },
                        TransportDetail::H3 {
                            lost_packets: b, ..
                        },
                    ) => Some(b.saturating_sub(a)),
                    _ => None,
                };
            }
            last_wire = Some((p.id, t));
        }
        val["payload_kbps"] = json!(speed);
        serde_json::to_writer(&mut transport, &val)?;
        transport.push(b'\n');
        chart.push(json!([
            p.ms,
            p.carrier,
            speed.map(|v| v[0]),
            speed.map(|v| v[1]),
            sample.transport.map(|t| t.rtt_us as f64 / 1000.),
            loss,
            sample.transport.map(|t| t.queued_bytes),
            p.mtu_drops,
            p.tx,
            p.rx,
            p.id
        ]));
        prev = Some(*sample);
    }
    rtts.sort_unstable();
    jitter.sort_unstable();
    timeline.make_contiguous().sort_by_key(|e| e.ms);
    let confirmations = h
        .events
        .iter()
        .filter(|e| e.name == "probe" && e.result == "ok")
        .map(|e| e.id)
        .collect::<std::collections::BTreeSet<_>>();
    let summary = json!({"peer_probe_confirmed":confirmations,"delivery":delivery,"samples":h.samples.len(),"transport_samples":rtts.len(),"events":timeline.len(),"attached":h.events.iter().filter(|e|e.name=="attached").count(),"failed_attempts":h.events.iter().filter(|e|e.name=="attach").count(),"recoveries":h.events.iter().filter(|e|e.name=="recovery"&&e.result=="ok").count(),"rtt_p50_us":percentile(&rtts,50),"rtt_p95_us":percentile(&rtts,95),"rtt_change_p95_us":percentile(&jitter,95),"possible_stalls":stalls});
    append(
        &mut builder,
        "manifest.json",
        &serde_json::to_vec_pretty(&manifest)?,
    )?;
    append(
        &mut builder,
        "summary.json",
        &serde_json::to_vec_pretty(&summary)?,
    )?;
    append(&mut builder, "events.jsonl", &lines(&timeline)?)?;
    append(&mut builder, "network.jsonl", &lines(&h.network)?)?;
    append(&mut builder, "resources.jsonl", &lines(&h.resources)?)?;
    append(&mut builder, "transport.jsonl", &transport)?;
    let data = json!({"summary":summary,"manifest":manifest,"events":timeline,"resources":h.resources,"network":h.network,"chart":chart});
    let html =
        include_str!("report.html").replace("/*DATA*/", &data.to_string().replace('<', "\\u003c"));
    append(&mut builder, "report.html", html.as_bytes())?;
    let bytes = builder.into_inner()?.finish()?;
    if bytes.len() > 5_800_000 {
        return Err(io::Error::other("diagnostics exceeds IPC limit"));
    }
    Ok(bytes)
}

/// Snapshot in the process that owns the tunnel. Encoding never runs on the
/// actor or carrier tasks. Do not mix the report with arbitrary tracing files.
pub async fn export(app: String) -> Result<Vec<u8>, String> {
    static BUSY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let guard = BUSY.try_acquire().map_err(|_| "busy")?;
    if app.len() > 48
        || !app
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
    {
        return Err("invalid version".into());
    }
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let (h, at) = {
            let mut state = locked();
            let at = now();
            state.prune(at);
            (state.clone(), at)
        };
        build(h, SKIPPED.load(Ordering::Relaxed), &app, at).map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "diagnostics worker stopped")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Read;
    fn sample(time: u64, id: u64, bytes: u64) -> Sample {
        let data = Payload {
            ms: time,
            id,
            carrier: "H3",
            tx: bytes,
            rx: 10,
            tx_packets: bytes / 1280,
            rx_packets: 1,
            mtu_drops: 0,
            last_rx_age_ms: Some(time),
            first_rx_ms: Some(100),
        };
        let t = TransportStats {
            connection: id,
            rtt_us: time % 1473 + 1000,
            min_rtt_us: 1000,
            cwnd_bytes: 100000,
            path_mtu: 1350,
            queued_bytes: time % 1200,
            tx_bytes: bytes + 128,
            rx_bytes: 56,
            queue: Default::default(),
            detail: TransportDetail::H3 {
                congestion: foldfin::transport::Congestion::Cubic,
                lost_packets: time / 5000,
                sent_packets: bytes / 1280,
                congestion_events: 3,
                black_holes: 0,
            },
        };
        Sample {
            data,
            transport: Some(t),
        }
    }
    fn unpack(bytes: &[u8]) -> BTreeMap<String, String> {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        tar.entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let mut body = String::new();
                entry.read_to_string(&mut body).unwrap();
                (entry.path().unwrap().to_string_lossy().into_owned(), body)
            })
            .collect()
    }
    #[test]
    fn incident_is_local_self_contained_and_resets_deltas() {
        let mut h = History {
            mode: DiagnosticMode::Detailed,
            ..Default::default()
        };
        for i in 0..=12 {
            h.sample(sample(i * 500, 42, 1280 * i))
        }
        h.sample(sample(6300, 43, 1));
        h.event(
            42,
            "attach",
            reason(&foldfin::error::Error::InvalidConfig(
                "secret.example:443".into(),
            )),
            None,
            None,
        );
        let bytes = build(h, 1, "test", 6300).unwrap();
        let files = unpack(&bytes);
        assert_eq!(files.len(), 7);
        assert!(files.values().all(|s| !s.contains("secret.example")));
        assert!(!files["report.html"].contains("/*DATA*/"));
        assert!(files["report.html"].contains("default-src 'none'"));
        let summary: Value = serde_json::from_str(&files["summary.json"]).unwrap();
        assert_eq!(summary["possible_stalls"].as_array().unwrap().len(), 1);
        let last: Value =
            serde_json::from_str(files["transport.jsonl"].lines().last().unwrap()).unwrap();
        assert_eq!(last["payload_kbps"], Value::Null);
        assert_eq!(last["rtt_change_us"], Value::Null);
    }
    #[test]
    fn mode_limits_and_retention_are_bounded() {
        for mode in [
            DiagnosticMode::Normal,
            DiagnosticMode::Detailed,
            DiagnosticMode::Research,
        ] {
            let mut h = History {
                mode,
                ..Default::default()
            };
            for i in 0..40000 {
                h.sample(sample(i * 250, i, i * 10));
            }
            assert!(h.samples.len() <= mode.capacity());
            assert!(h.evicted > 0);
            h.prune(40000 * 250 + mode.window());
            assert!(h.samples.is_empty());
        }
    }
    #[test]
    fn idle_periods_do_not_count_as_stalls() {
        let mut h = History::default();
        for i in 0..10 {
            h.sample(sample(i * 5000, 3, 1280))
        }
        let files = unpack(&build(h, 0, "test", 45000).unwrap());
        let summary: Value = serde_json::from_str(&files["summary.json"]).unwrap();
        assert_eq!(summary["possible_stalls"], json!([]));
    }
    #[test]
    #[ignore = "release timing of the recorder and full research export"]
    fn recorder_cost() {
        use std::hint::black_box;
        for mode in [
            DiagnosticMode::Normal,
            DiagnosticMode::Detailed,
            DiagnosticMode::Research,
        ] {
            let mut h = History {
                mode,
                ..Default::default()
            };
            let mut n = 1u64;
            let now = Instant::now();
            for i in 0..100000 {
                n = n.wrapping_mul(6364136223846793005).wrapping_add(1);
                let mut point = sample(i * 250, 7, i * 789214 + n % 470230);
                let t = point.transport.as_mut().unwrap();
                t.rtt_us = n % 200000;
                t.queued_bytes = n % 1000000;
                t.cwnd_bytes = n % 400000;
                t.rx_bytes = i * 788888 + n % 488888;
                point.data.rx = t.rx_bytes.saturating_sub(250);
                if mode == DiagnosticMode::Normal {
                    point.transport = None;
                }
                h.sample(black_box(point));
            }
            let ns = now.elapsed().as_nanos() / 100000;
            let count = h.samples.len();
            let started = Instant::now();
            let archive = build(h, 0, "bench", 25000000).unwrap();
            println!(
                "{mode:?} {ns} ns/record, {} B/sample, {count} samples, {} compressed bytes in {:?}",
                size_of::<Sample>(),
                archive.len(),
                started.elapsed()
            );
        }
    }
}
