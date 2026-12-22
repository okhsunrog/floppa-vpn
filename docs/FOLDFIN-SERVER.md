# Foldfin server operations

The server path is `floppa-server` (authenticated control API), PostgreSQL (existing
accounts, subscriptions and installations), and `floppa-foldfin --features node`
(regional packet process). The protocol crate owns neither accounts nor deployment.
The node shares one persistent TUN/router between its TCP/H2 and UDP/H3 listeners.
It serves device-level VPN; the standalone Foldfin CLI retains its SOCKS proxy mode.

## Plan access

Migration `0027_foldfin_plan_access.sql` adds `plans.foldfin_enabled`, disabled by
default for existing and new plans and enabled initially only for `name = 'admin'`.
The admin plan editor/API can grant it to additional plans later. This is a plan
entitlement, not a bypass for every account with `users.is_admin`.

Both configuration issuance/refresh and the node's grant snapshot require this flag
in addition to the active subscription and region entitlement. Disabling the flag
revokes existing credentials and notifies nodes; reconciliation closes their sessions.
A node disconnected from PostgreSQL retains only its existing bounded authorization
lease, as for other revocations. Re-enabling the flag requires fresh issuance.

WireGuard/AmneziaWG/VLESS still have no per-plan protocol switch; region grants and
private-network grants remain independent. The flag is a Foldfin rollout control,
not a general protocol allowlist.

### Admin-only pilot

Before registering the first node, check the active subscribers of the private
`admin` plan, its allowed regions and any existing rows in `foldfin_nodes`.
Every active subscriber to that plan can use the enabled nodes in those regions.
The existing standalone Foldfin service has separate credentials and does not
enforce Floppa plans. Use a dedicated listener for `floppa-foldfin`.

After migration 0027, run the packaged `deploy/admin-pilot.sql` once with the
deployment role. From the source checkout, use the intended Floppa database
connection and run

```sh
psql -X -v ON_ERROR_STOP=1 -f floppa-foldfin/deploy/admin-pilot.sql
```

Stop deployment on any error. The script requires an existing private `admin`
plan and applies the flags atomically. It **revokes existing Foldfin credentials
on all other enabled plans in all regions**. Repeating the script preserves
admin credentials. It leaves subscriptions and region assignments unchanged.
The plan editor can still grant access later. Keep this step out of routine
upgrades so future grants survive.

Verify that `SELECT name FROM plans WHERE foldfin_enabled` returns only `admin`.
Test issuance and traffic using an admin subscription, then verify refusal
for an ordinary subscription in the same region. To stop the pilot, disable
Foldfin on the admin plan. Stop the dedicated service too if an immediate
cutoff is required while the node cannot reach PostgreSQL.

## Provisioning API

1. Authenticate through the existing Floppa API and bind the session to an installation
   with the existing installation endpoint. Select an entitled region.
2. `POST /me/foldfin/config` with `{}` creates a device grant. A second request returns
   409; use `{"rotate":true}` explicitly to replace a lost or compromised credential.
3. The 201 response contains `device_id`, `revision`, and a Foldfin v2 `config` document.
   The shared client automatically wraps and stores it through the tunnel actor.
   The response has `Cache-Control: no-store`. Store the secret privately on the client.
4. `GET /me/foldfin/devices` lists owned allocations and node acknowledgement, without
   token plaintext or digest. `DELETE /me/foldfin/devices/{id}` revokes an owned grant.

Tokens contain 256 random bits; only SHA-256 digests are stored. A metadata refresh
returns the credential supplied by the client after verifying its digest and session.
A device uses one quota slot across WG/AWG/Foldfin. Subscription locks serialize
concurrent issuance; regional allocation locks prevent address collisions. Addresses
stay stable through token rotation and reconnection. Logout revokes grants issued by
that API session; changing installation region revokes its previous grants.
Subscription expiry, region entitlement withdrawal, installation deletion and node
disable are reconciled by the node. A credential is a bearer secret, not a hardware
identity. The response is provisioning, not proof that the node is currently serving.
Private-network, speed and subscription-plan changes increment the configuration
revision. A client with an older revision should explicitly reprovision/rotate;
simple expiry extensions preserve the revision and live connection.

## Reconciliation and policy

The node subscribes before its initial repeatable-read snapshot. Notifications are
hints; a periodic complete snapshot remains authoritative. Every row is validated
before applying any update. An unchanged grant extends its lease and preserves open
flows. Changed token, speed or private-network rights replace the grant and close its
old sessions. A successful apply acknowledges only the matching device revision.

Default sync interval: 30 seconds. Default offline authorization horizon: one hour,
always shortened to subscription expiry. A failed read/validation does not extend old
leases. Expired leases cannot be revived; reconciliation can install a new lease for
a fresh connection. Set `lease_secs` to the desired outage/revocation tradeoff
(2 sync intervals to 24 hours). `last_sync_at` and `applied_revision` are observational;
a stale heartbeat must not be treated as current readiness.

The bounded node supports 4096 active grants. Source addresses are checked by Foldfin;
Floppa's packet adapter denies client-to-client and ungranted private destinations in
both directions. A default route does not grant private access. Explicit plan private
networks supplement the node routes. Pools cannot overlap another Foldfin region.
Kernel ICMP errors quoting the client's packets remain usable for PMTU/TTL discovery.
Each device has a separate token bucket in each direction, using the plan Mbps limit
with a 64 KiB burst. This is per-device bandwidth, not aggregate account accounting.
There is no traffic-quota accounting feature added by this change.

## Transport settings

Omit `[public.tuning]` for throughput queues and CUBIC. The API omits the default
settings from the v2 document so existing clients can keep using it. Older clients
reject unknown fields. Upgrade the API, node and clients before registering a
non-default configuration. The settings are part of the public node metadata,
which is immutable while device allocations exist, including revoked rows.

To enable adaptive pacing in both directions, add this table to the node config
before registration.

```toml
[public.tuning]
queue = "adaptive"
```

Other queue policies are `throughput`, `responsive` and `fair`. The optional
`upload_mbps` (client) and `download_mbps` (node) accept positive integers.
These specify pacing targets, or upper bounds for adaptive pacing. Subscription
limits still apply independently. `quic_cc` accepts `cubic` or experimental `bbr`
and affects H3 only. The node exports current and peak queued bytes and counts
drops due to full queues or the shared memory budget.

## Deployment

Build `cargo build --release -p floppa-foldfin --features node`, or
`just package-foldfin-server` for the static musl artifact. The latter includes config,
service, SQL role and certificate hook examples and both source revisions. The musl
builder fetches Foldfin and its H3 patches from the public Git repository at the
locked revision; no adjacent source checkout is required. The packaged
`FOLDFIN_REVISION` records this dependency revision.

Apply the main Floppa migrations, including `0025_foldfin.sql`, `0026_foldfin_policy_revisions.sql` and `0027_foldfin_plan_access.sql`, through the normal API
deployment. Create the `floppa-foldfin` system user. Install the binary in
`/usr/local/bin`, config in `/etc/floppa-foldfin/config.toml` and secrets as
`root:floppa-foldfin`, mode 0640. Start from `floppa-foldfin/deploy/` examples.
Use a public CA certificate for the configured DNS name; do not distribute a private
CA key. IPv4-only nodes omit `ipv6_pool`, IPv6 routes and IPv6 DNS together.

Run `floppa-foldfin --config <file> network --uplink <physical-egress>` to render
networkd TUN/address sections and a dedicated nftables table from the public plan.
Review and split the printed sections into the named networkd files and an nftables
include. Load them using the host's existing network/firewall manager. The node never
runs `ip`, changes sysctls or rewrites the default route. Explicitly enable forwarding
in deployment, permit the listen port over TCP **and** UDP, and permit forwarding
between TUN and egress in the existing firewall. The example uses IPv4/IPv6 NAT for
internet exits; routed deployments replace NAT with upstream return routes. Private
networks on another interface need an explicit firewall adaptation. Check pools
against existing WG/AWG, LAN and other host routes before registration.

With deployment credentials, run `floppa-foldfin --secrets <deployment-secrets> register`
once. Registration is explicit and never happens during normal restarts. Metadata is
immutable while allocations exist; drain/reprovision explicitly when changing pools,
endpoints, routes, DNS or trust anchors. Keep the deployment credentials out of the
service. `deploy/node-role.sql` documents a restricted serving role (read grants,
update acknowledgements/heartbeat only); provision its password separately and require
verified PostgreSQL TLS. The role observes all regions; per-region RLS is not present.

Install `systemd/floppa-foldfin.service`, start it after the persistent TUN exists,
and observe the journal and loopback-only metrics on port 9104. The service owns no
CAP_NET_ADMIN, firewall or routing privileges. It exits on packet-device or listener
failure so systemd can restart it. SIGTERM/SIGINT joins listeners and the router.
Stopping it leaves the deployment-owned persistent interface and firewall in place.
Remove those through the same network/firewall manager when uninstalling.

## Certificates

Use the host's existing ACME client for issuance/renewal. Install
`scripts/foldfin-install-certificate.sh` and configure the ACME deploy hook as:

```
/usr/local/sbin/foldfin-install-certificate vpn.example.com "$RENEWED_LINEAGE"
```

The hook checks SAN, near-term expiry and key correspondence, installs root-owned
0640 PEMs into a versioned directory, atomically switches `tls/current`, and requests
systemd reload when running. Run it once before initial registration/start. SIGHUP
validates the whole PEM pair and atomically updates the shared H2/H3 resolver. Invalid
reloads keep the old identity; existing TLS connections survive valid rotation.
Monitor reload failures and certificate expiry. Previous identity directories are
retained for explicit rollback; prune them according to deployment retention policy.
Self-signed development certificates require explicit client trust and a separate
trust-anchor migration when replaced.

## Validation boundary

Database/API tests exercise policy revisions, quota races, ownership, digest storage, stable rotation,
logout, region change and metadata conflicts. Real local H2/H3 tests exercise routed
IPv4/IPv6 packets, policy isolation, unchanged lease renewal, rotation, failed snapshot
expiry, restoration, subscription deadlines, actual DB-pool unavailability and explicit
revocation. Packet-device failure closes both listeners. TLS tests verify both carriers with live
connections across certificate replacement. The three-namespace `tests/integration/test_foldfin_node.py` also passed with the
static musl node running unprivileged, real TUN and generated nftables rules: IPv4/IPv6
TCP, UDP and ICMP over H2/H3, followed by joined process and namespace cleanup.
These local checks do not imply a Singapore deployment or physical Android acceptance.

To repeat that acceptance, use a fresh migrated disposable database and pass its Unix
socket URL with `--database-url`, built node/client paths and a new artifact directory
with `--output`. It creates no host veth, changes no host routes and makes no WAN requests.
Only namespace forwarding sysctls are changed. Fixture DB rows are intentionally left
in the disposable DB for inspection; drop that DB afterward.

For a Linux actor recovery test, also pass `--actor-binary` pointing to the
`floppa-vpn-core` example `foldfin_recovery`. Put `floppa-network-helper` next
to that executable and build it with a `FLOPPA_HELPER_PATH` that includes
`ip` and `nft`. The host directories `/run/floppa-vpn` and `/var/lib/floppa-vpn`
must exist as mount points for private test directories inside a mount namespace.
The driver imports a synthetic v2 document, connects with adaptive queues,
drops large UDP datagrams on the client path and waits for H2. It checks the
reported carrier, TUN index, address, connection time, dual-stack traffic and
teardown. Account login and system DNS changes are outside this test.

Server rollout still needs a prepared deployment TUN/firewall, ACME integration and
physical-interface Singapore acceptance in the isolated namespace harness. Existing
proxy/static-peer tests are not evidence of this new multi-user node running remotely.

Validation on 2026-10-17: 177 Rust tests passed across core/server/node suites, one
existing external Telegram TLS test remained ignored. Workspace offline check,
Clippy with warnings denied for project code, Rust formatting, regenerated OpenAPI
and SQLx cache, frontend build, shellcheck, nftables check and systemd unit validation
passed. The node built as static musl ELF. Existing vendored h3 warnings are unchanged.
Artifacts: `/home/okhsunrog/tmp_zfs/codex_tmp/foldfin-server-review/`;
real namespace acceptance: `node-netns-1/`.

### Client configuration refresh

The normal client sync calls `POST /me/foldfin/config` after installation registration.
The optional `token` field proves possession of the current installation/session
credential: a valid token returns current metadata and revision without changing
its digest or disconnecting sessions. `rotate: true` remains the explicit replacement
path when a credential was lost. The server still stores only SHA-256 digests.
Clients never interpret an unanswered request as a reason to rotate.
