#!/usr/bin/env python3
"""Bring real tunnels up on a real macOS machine and check what they do to it.

    cargo build -p floppa
    cargo build -p floppa-vpn-core --example tunnel_test_server
    python3 tests/macos/tunnel.py target/debug

The far end is `tunnel_test_server` on loopback, so nothing outside the machine is needed. It takes
over the machine's default route and DNS for as long as it runs, and needs passwordless sudo: made
for a CI runner, not for a desktop somebody is using.
"""

import json
import re
import signal
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

IFACE = "utun770"
RESOLVED = "198.51.100.7"  # what the test server answers to every DNS question
ANYWHERE = "198.51.100.1"  # a documentation address: only the tunnel can answer for it
DNS_KEY = "State:/Network/Service/dev.okhsunrog.floppa-vpn/DNS"


def run(*command: str, timeout: float = 15, stdin: str | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(command, capture_output=True, text=True, timeout=timeout, input=stdin)


def wait_for(what: str, check, timeout: float = 15):
    deadline = time.monotonic() + timeout
    while True:
        if result := check():
            return result
        if time.monotonic() > deadline:
            raise AssertionError(f"timed out waiting for: {what}")
        time.sleep(0.25)


def routes() -> str:
    return run("netstat", "-rn", "-f", "inet").stdout


def default_route() -> tuple[str, str] | None:
    """Gateway and interface of the ordinary default route."""
    for line in routes().splitlines():
        fields = line.split()
        if fields[:1] == ["default"] and "I" not in fields[2]:
            return fields[1], fields[3]
    return None


def route_interface(address: str) -> str | None:
    found = re.search(r"interface: (\S+)", run("route", "-n", "get", address).stdout)
    return found and found[1]


def interface_exists() -> bool:
    return run("ifconfig", IFACE).returncode == 0


def dns_entry() -> bool:
    return "ServerAddresses" in run("scutil", stdin=f"show {DNS_KEY}\nquit\n").stdout


def resolve(name: str) -> str | None:
    """Through the system resolver, the way applications do it, not by asking a server directly."""
    out = run("dscacheutil", "-q", "host", "-a", "name", name, timeout=40).stdout
    found = re.search(r"ip_address: (\S+)", out)
    return found and found[1]


def ping() -> bool:
    return run("ping", "-c", "1", "-t", "2", ANYWHERE).returncode == 0


class Client:
    """`floppa connect --config`, as a person would run it."""

    def __init__(self, binary: Path, config: Path, log: Path):
        self.log = log.open("a")
        self.log.write(f"\n===== {config.name}\n")
        self.log.flush()
        self.sudo = subprocess.Popen(
            ["sudo", "-n", f"RUST_LOG=info", str(binary), "connect", "--config", str(config)],
            stdout=subprocess.PIPE,
            stderr=self.log,
            text=True,
        )
        # `READY` is the client's own promise that the tunnel carries traffic.
        assert self.sudo.stdout.readline().strip() == "READY", "the client did not connect"

    def signal(self, name: str) -> int:
        assert run("sudo", "-n", "pkill", f"-{name}", "-x", "floppa").returncode == 0
        return self.sudo.wait(timeout=30)

    def stop(self) -> None:
        assert self.signal("INT") == 0, "the client reported a failure on the way out"


def assert_untouched(before: tuple[str, str] | None) -> None:
    """The machine is as it was: nothing of ours is left on it."""
    wait_for("the interface to go", lambda: not interface_exists())
    assert not dns_entry(), "the tunnel's DNS servers were left behind"
    assert IFACE not in routes(), "routes through the tunnel were left behind"
    assert default_route() == before, f"the default route changed: {before} -> {default_route()}"
    assert resolve(f"{uuid.uuid4().hex}.floppa.test") is None, "names still resolve in the tunnel"


def amneziawg(binary: Path, configs: Path, log: Path, before) -> None:
    client = Client(binary, configs / "awg.conf", log)
    settings = run("ifconfig", IFACE).stdout
    assert "inet 10.77.0.2" in settings and "mtu 1280" in settings, settings
    assert route_interface(ANYWHERE) == IFACE
    assert route_interface("127.0.0.1") == "lo0", "loopback was drawn into the tunnel"
    assert default_route() == before, "the system's own default route must stay in place"
    wait_for("a ping through the tunnel", ping)
    name = f"{uuid.uuid4().hex}.floppa.test"
    wait_for("the tunnel's DNS servers to answer", lambda: resolve(name) == RESOLVED)
    client.stop()
    assert_untouched(before)


def vless(binary: Path, configs: Path, log: Path, before) -> None:
    client = Client(binary, configs / "vless.txt", log)
    # The one engine that would otherwise pick an interface name of its own.
    assert interface_exists(), f"VLESS did not come up on {IFACE}"
    page = run("curl", "-sS", "--max-time", "10", f"http://{RESOLVED}/")
    assert page.stdout == "through the tunnel", page
    client.stop()
    assert_untouched(before)


def killed(binary: Path, configs: Path, log: Path, before) -> None:
    client = Client(binary, configs / "awg.conf", log)
    client.signal("KILL")
    wait_for("the interface to die with its process", lambda: not interface_exists())
    # What the kernel does not clean up, and the reason the rollback journal exists. If this ever
    # stops being true the rest of this check proves nothing.
    assert dns_entry(), "expected the DNS entry to outlive a killed client"
    client = Client(binary, configs / "awg.conf", log)
    wait_for("a ping after recovering from the crash", ping)
    client.stop()
    assert_untouched(before)


def network_lost(binary: Path, configs: Path, log: Path, before) -> None:
    """The network goes away under the tunnel and comes back."""
    client = Client(binary, configs / "awg.conf", log)
    wait_for("a ping before the network goes", ping)
    gateway, _ = before
    offset = log.stat().st_size
    assert run("sudo", "-n", "route", "-n", "delete", "default").returncode == 0
    try:
        time.sleep(3)
    finally:
        if default_route() is None:
            run("sudo", "-n", "route", "-n", "add", "default", gateway)

    def reconnected() -> bool:
        with log.open() as stream:
            stream.seek(offset)
            return "Configuring DNS servers" in stream.read()

    wait_for("the client to rebuild the tunnel", reconnected, 40)
    wait_for("a ping after the network came back", ping, 30)
    client.stop()
    assert_untouched(before)


LABEL = "dev.okhsunrog.floppa-vpn"
INSTALLED = Path("/Library/PrivilegedHelperTools") / LABEL


def service(binary: Path, configs: Path, log: Path, before) -> None:
    """One `sudo` to install, and none after that."""

    def floppa(*args: str) -> subprocess.CompletedProcess:
        return run(str(binary), *args, timeout=60)

    def ok(*args: str) -> str:
        result = floppa(*args)
        assert result.returncode == 0, f"floppa {' '.join(args)}: {result.stdout}{result.stderr}"
        return result.stdout.strip()

    def as_root(*command: str) -> subprocess.CompletedProcess:
        return run("sudo", "-n", *command, timeout=90)

    def install() -> None:
        result = as_root(str(binary), "service", "install")
        assert result.returncode == 0, result.stderr

    assert floppa("service", "install").returncode != 0, "installed without administrator rights"
    install()
    try:
        assert ok("status") == "disconnected"
        outsider = as_root("-u", "nobody", str(INSTALLED), "status")
        assert "may not use it" in outsider.stderr, outsider.stderr

        ok("import", str(configs / "awg.conf"))
        assert ok("connect") == "READY"
        # The command is over, and the tunnel is not.
        wait_for("a ping after the client has exited", ping)
        assert ok("status").startswith("connected")

        assert as_root("launchctl", "kill", "KILL", f"system/{LABEL}").returncode == 0
        wait_for("the killed service's interface to go", lambda: not interface_exists())
        wait_for("launchd to restart it and the tunnel to return", ping, 60)

        install()  # over a running one, as after an update
        wait_for("the tunnel to return after an update", ping, 30)

        ok("disconnect")
        assert_untouched(before)
        assert as_root("launchctl", "kickstart", "-k", f"system/{LABEL}").returncode == 0
        wait_for("the restarted service", lambda: floppa("status").returncode == 0, 30)
        assert ok("status") == "disconnected", "a restart brought back a tunnel that was turned off"
        assert ok("autostart", "on") == "on"
    except Exception:
        with log.open("a") as stream:
            stream.write(as_root("sh", "-c", "tail -n 400 /var/log/floppa-vpn/*").stdout)
        raise
    finally:
        removed = as_root(str(binary), "service", "uninstall")
    assert removed.returncode == 0, removed.stderr
    assert as_root("launchctl", "print", f"system/{LABEL}").returncode != 0, "still loaded"
    assert not INSTALLED.exists() and not Path("/var/run/floppa-vpn/vpn.sock").exists()
    assert_untouched(before)


def main() -> int:
    binaries = Path(sys.argv[1]).resolve()
    before = default_route()
    print(f"default route: {json.dumps(before)}")
    assert not interface_exists(), f"{IFACE} is already in use"
    failures = 0
    with tempfile.TemporaryDirectory() as directory:
        configs = Path(directory)
        log = configs / "client.log"
        server = subprocess.Popen(
            [str(binaries / "examples" / "tunnel_test_server"), directory],
            stdout=subprocess.PIPE,
            text=True,
        )
        try:
            assert server.stdout.readline().strip() == "READY", "the test server did not start"
            for check in (amneziawg, vless, killed, network_lost, service):
                started = time.monotonic()
                try:
                    check(binaries / "floppa", configs, log, before)
                except Exception as error:  # noqa: BLE001 - every check runs, whatever broke
                    failures += 1
                    print(f"FAIL {check.__name__}: {type(error).__name__}: {error}")
                    print(routes(), run("scutil", "--dns").stdout[:3000], sep="\n")
                    run("sudo", "-n", "pkill", "-INT", "-x", "floppa")
                    time.sleep(5)
                    run("sudo", "-n", "pkill", "-KILL", "-x", "floppa")
                    time.sleep(1)
                else:
                    print(f"ok   {check.__name__} ({time.monotonic() - started:.1f}s)")
        finally:
            server.send_signal(signal.SIGTERM)
            if failures:
                print("===== client log", log.read_text() if log.exists() else "(none)", sep="\n")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
