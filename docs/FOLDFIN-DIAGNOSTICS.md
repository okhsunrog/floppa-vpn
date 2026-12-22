# Foldfin connection diagnostics

The proposed [shared diagnostics architecture](DIAGNOSTICS-ARCHITECTURE.md) is a design draft. This guide describes the current client.

Open **Settings → Diagnostics → Foldfin** and choose a mode. Connect with Foldfin,
reproduce the problem and use **Report a problem · Save report**. The native
file picker saves a gzip-compressed tar archive. Extract it and open
`report.html` offline. There is no automatic upload. The separate verbose log
capture is unnecessary for this report and may contain more identifying information.

## Ownership and retention

The owner is the process running the connection actor. This is the Android
`:vpn` process, the system service on managed Linux installations, or the
application itself in standalone mode. Reopening the interface reads the
owner's status over its existing socket. An older protocol-9 service can still
connect normally, but must be updated to advertise report support. Service
users share the same tunnel and history. Restarting the owner drops the
in-memory history and resets the mode to Normal. The UI can clear history
without disconnecting the tunnel. Counters on an already running connection
remain cumulative until that carrier closes.

| Mode | Retention | Transport | Device |
| --- | --- | --- | --- |
| Normal | 15 min, up to 256 points | Payload totals on existing actor observations, about every 5 s | No resource sampler |
| Diagnostics | 15 min, up to 2,048 points | About 500 ms | 15 s |
| Research | 2 h, up to 28,800 points | Every engine sample, 500 ms or 250 ms for adaptive | 5 s |

Changing between Normal and either detailed mode requires a new connection
to attach or remove the transport observer. No setting change interrupts the
tunnel. Switching back to Normal immediately discards further detailed samples.
Events, profiles, network changes and resource measurements have separate
count limits. Export prunes expired records and compresses a snapshot on a
blocking worker. A busy recorder skips a sample instead of blocking packet IO.
The archive records eviction and skip counts. Linux and Android use base64
for compressed data on the JSON RPC channel. The gzip size limit is 5.8 MB.

## Reading a report

- `manifest.json` includes the app version, engine revision, OS, architecture,
  mode and connection profiles. Time is monotonic in milliseconds. The UTC
  export timestamp and snapshot offset can help compare a run with node metrics.
  The random attachment identifier stays local. It changes on recovery.
- `events.jsonl` includes time to an address candidate (including cache hits),
  socket preparation, TCP, TLS/H2, QUIC/TLS, candidate probes, the Auto decision,
  CONNECT-IP, first received payload, liveness, loss and recovery. Failures are
  mapped to a fixed vocabulary. Resolution can complete before the first dial.
  The first receive delay starts at the dial attempt. A probe can succeed while
  IP forwarding is still broken. A client timeout cannot prove server arrival.
- `transport.jsonl` contains cumulative inner IP bytes and packet counts, MTU
  drops, and optional transport samples. H2 uses Linux TCP_INFO including
  retransmissions and IP PMTU. H3 uses Quinn UDP payload, path datagram capacity,
  congestion events, loss and black-hole counters. MTU values and loss units
  differ between carriers. Missing kernel fields are unavailable. Compare
  deltas for the same attachment only. The rate pair is upload then download
  in decimal kbit/s. RTT changes measure variation between consecutive samples.
- `network.jsonl` reports coarse network classes. Cellular generations depend
  on what Android exposes without extra permissions. Linux interface class is
  inferred from the default route. Unknown values are expected.
- `resources.jsonl` records process CPU time and resident memory. On Android,
  screen, idle, thermal and device-wide battery counters depend on OS support.
  Charge is in microampere-hours. Scheduler wakeups and context switches, when
  exposed, describe the main thread. They do not measure phone wakeups or
  energy consumed specifically by Foldfin.
- `summary.json` includes per-attachment delivery, RTT percentiles, probe
  confirmations and possible receive stalls. A stall requires continuing
  outbound payload without inbound progress for at least five seconds.
  One-way flows can trigger this heuristic. A missing response is insufficient
  for attributing filtering to a particular network or device.
- `report.html` includes interactive graphs, incident timeline and resource
  table. It runs without a server or external assets.

The recorder never ingests user packets, visited hosts, DNS questions,
peer addresses, wireless identifiers, subscriber IDs, credentials, certificate
contents or raw error strings. Known Floppa endpoints are reduced to region
labels. The archive still reveals timing, device context, volume and coarse
network transitions. Review it before sharing.

## Regression and performance checks

Run `cargo test --locked -p floppa-vpn-core` to exercise retention, idle gaps,
archive isolation and service reconnection. The node namespace acceptance test
with `--actor-binary` also verifies H3 → H2 recovery, packet counters, first
receive observations and the absence of fixture secrets and addresses in all
seven files. See [node validation](FOLDFIN-SERVER.md#validation-boundary).

For independent local release measurements, run

```sh
cargo test --locked --release -p floppa-vpn-core --lib recorder_cost -- --ignored --nocapture
cargo test --locked --release -p floppa-vpn-core --test foldfin diagnostic_overhead -- --ignored --nocapture --test-threads=1
```

The first measures in-memory history operations and synthetic archive generation.
The second rotates three modes over six transfers per mode and carrier, checking
every packet of each 256 MiB transfer over encrypted loopback. Timing is
machine-dependent. It does not predict radio energy consumption.
