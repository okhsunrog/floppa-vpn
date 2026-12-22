# Floppa VPN diagnostics

Open **Settings → Diagnostics** after a problem. **Mark this moment** bookmarks
the available history. **Save report** writes one local archive. Either works
without starting a capture or reconnecting. Open the extracted `report.html`
offline. The app does not upload it. Each active protocol contributes its own
measurements automatically.

The CLI uses the same reader and exporter. It can inspect local history without
creating an in-process tunnel. The destination must be a new file.

```sh
floppa diagnostics mark
floppa diagnostics history
floppa diagnostics export ./floppa-report.tar.gz
```

The client shows up to 100 recent events. Refresh to see later observations.
In a service deployment the owner continues recording when the GUI exits. If
the service is missing, incompatible or cannot release the history to this
caller, the report can still contain local evidence. Look for the coverage flags.

## What is recorded

* The UI, CLI and tunnel owner use the same bounded recorder. Each process
  writes its own files in a role directory under `diagnostics-v2`. The parent
  is the desktop configuration directory, the private application data directory
  on Android or the system service state directory. The client merges the
  available sources by wall time. Use the run and sequence numbers for ordering
  within a process. Elapsed time can exclude suspend.
* The actor records connection stages, intent, state transitions, recovery
  operations, unwind reasons and the rollback result. A start with no matching
  outcome in the same run stays unresolved. A successful later connection
  does not close an earlier operation.
* The existing observation loop supplies aggregate traffic, normally about
  once a second. A receive pause is flagged after two seconds of successive
  outbound progress without inbound progress. Receipt resumes on inbound
  progress. A missing observation, a long sampling gap or decreasing counters
  starts a fresh baseline. Silence during buffered playback is ambiguous.
  Shorter interruptions, traffic on just one flow and loss with no outgoing
  traffic can escape the detector. No packet capture or extra pings are needed.
* WG and AWG expose handshake age where available. VLESS contributes engine
  traffic and connection stages. Foldfin adds candidate observations, transport
  selection, CONNECT-IP, payload and wire counters, RTT, congestion, MTU,
  retransmissions on H2 and local packet loss on H3. These loss metrics have
  different meanings. A remote control stream ending cannot identify why the
  server closed it. A peer cancellation has its own code when the remote
  supports it. The adapter reads typed carrier failure evidence before
  detach. Local H3 discards are separate from outbound loss. The three
  entries of `local_drops` count invalid input, queue pressure and stale
  packets, respectively. An older sample without these values remains
  unknown. H3 wait time counts suspended sends, excluding immediate sends.
* Rust panic markers record the source line without message, path or stack.
  The UI records fixed codes for JS, Vue, rejected promises and failed API calls.
  Android 11 and later can supply previous exit reasons and signal numbers on
  the next launch. Other processes and WebView sandboxes are excluded. On an
  abrupt exit without system evidence the last event is only a lower bound.
  A missing clean exit does not establish a crash.

## Retention and access

A writer thread batches measurements and flushes lifecycle events. A process
can die before the queue drains. The archive contains complete records and
counts unreadable rows. The last 1,024 frames also live in process memory.
Each role rotates ten 512 KiB segments. Three additional bounded segments retain
windows around bookmarks, selected failures and receive pauses. A window takes
up to 384 recent frames from the preceding minute and up to 30 seconds of later
activity. Adjacent triggers share a window. Older records leave the report after
24 hours. File cleanup runs on rotation or startup. High traffic and frequent
launches can shorten retention. A merged snapshot holds up to 16,000 frames.

The Linux service authenticates readers using Unix socket credentials. A
non-root client can read the current service run from its accepted intent,
while it remains the latest controlling UID. Another UID or a service restart
ends that access. The service does not expose user IDs, paths or GUI journals.
Android processes share an application UID. A separate local client history is
available when the owner is offline.

The standard archive contains `manifest.json`, `summary.json`, `history.jsonl`
and `report.html`. Its typed records exclude raw errors, tokens, endpoint
addresses, queries and packet data. Time, coarse network type, region, traffic
volume and battery readings can still be sensitive. Text logging is configured
under **Developer logs**. Only an explicit attachment choice adds
`sensitive-logs.tar.gz` to a report. Review that attachment before sharing.

## Verification

Run the tests with the normal development environment.

```sh
cargo test --locked -p floppa-vpn-core -p floppa
cargo test --locked -p floppa-vpn-core --release --test foldfin diagnostic_overhead -- --ignored --nocapture --test-threads=1
vp test --run
```

The release test verifies the contents of each packet in a 256 MiB loopback
transfer. Compare on the same CPU with an earlier binary. Device power,
background suspension, GUI crashes and real network changes still need device
testing.
