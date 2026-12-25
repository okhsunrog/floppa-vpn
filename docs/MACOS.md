# macOS

The command-line client runs tunnels on macOS (Apple Silicon), held by a launchd service. There is
no app yet.

```bash
cargo build --release -p floppa
sudo target/release/floppa service install   # once, and again after an update
target/release/floppa login
target/release/floppa connect                # no sudo; the tunnel outlives the command
```

`floppa service install` copies the binary to `/Library/PrivilegedHelperTools`, where only root can
change it, and has launchd run it from `/Library/LaunchDaemons/dev.okhsunrog.floppa-vpn.plist`. It
creates the `floppa` group and adds the person who ran `sudo` to it: members may drive the tunnel,
nobody else may. `floppa service uninstall` removes all of that and leaves the configs and logs.

The service runs all the time rather than being started by its socket. So `floppa autostart on` needs
nothing else to bring the last connection back at boot. Killed or updated, the service restores the
tunnel that was up; a tunnel that was turned off stays off. Logs are a file a day, for a week, in
`/var/log/floppa-vpn`.

Without the service, `sudo floppa connect` holds a tunnel until Ctrl+C. `sudo`, because only root can
create a `utun` interface, and there is no persistent device a helper could prepare in advance as on
Linux.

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
`kill -9` and after the network disappears. Then the service: installed, used without `sudo`, refused
to an outsider, killed, updated in place and removed. The far end is
`floppa-vpn-core/examples/tunnel_test_server.rs` on loopback.

A loopback server needs no host route, so that route is checked by its own test and **not yet with
a tunnel to a remote server**. Also unchecked: connecting at boot, sleep and wake, moving between
Wi-Fi networks, IPv6, and living beside a corporate VPN. Those need a real machine.

## Next

The app as a client of the service, and an installer.
