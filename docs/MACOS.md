# macOS

The command-line client runs tunnels on macOS (Apple Silicon). There is no service and no app yet.

```bash
cargo build --release -p floppa
target/release/floppa login
sudo target/release/floppa connect      # holds the tunnel until Ctrl+C
```

`sudo` because only root can create a `utun` interface, and there is no persistent device a helper
could prepare in advance as on Linux.

## How it differs from the other desktops

| | |
|---|---|
| Interface | `utun770`. macOS names every tunnel `utun<N>`; asking for a fixed number keeps the name known before the interface exists. shoes-lite ignores the name on macOS, so for VLESS the interface is opened by us and lent to it as a descriptor |
| Routes | a routing socket (`platform/macos/route.rs`), not `/sbin/route`, which exits zero after a refused change |
| Reaching the server | a host route through the underlying network's gateway, as on Windows. Skipped when the server already has a more specific route |
| DNS | our own entry in the system configuration store, matching every name. Nobody else's settings are touched. It outlives a killed process, so it is journalled |
| Network changes | routing-socket events. Losing the gateway, or coming back online, rebuilds the tunnel; IPv6 arriving after IPv4 does not |
| State | `/var/db/floppa-vpn`, root only, whoever ran `sudo`. No keychain: the owner is root |

Another full-tunnel VPN that already holds the same routes is an error that names its interface.
Foldfin and destination exclusions are not implemented here.

## What CI checks

`.github/workflows/macos.yml` runs `tests/macos/tunnel.py` on a macOS runner: AmneziaWG and VLESS
carry traffic, system DNS goes through the tunnel, everything is put back on disconnect, after a
`kill -9` and after the network disappears. The far end is
`floppa-vpn-core/examples/tunnel_test_server.rs` on loopback.

A loopback server needs no host route, so that route is checked by its own test and **not yet with
a tunnel to a remote server**. Also unchecked: sleep and wake, moving between Wi-Fi networks, IPv6,
and living beside a corporate VPN. Those need a real machine.

## Next

1. `floppa service` under launchd, so that `sudo` is needed once, at installation.
2. The app as a client of that service, and an installer.
