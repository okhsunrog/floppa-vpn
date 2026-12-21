# Floppa VPN build and deployment helpers

# Set up git hooks (run once after cloning)
setup:
    ln -sf ../../scripts/pre-commit .git/hooks/pre-commit

release_dir := "release"

# Default server build and package use the production musl target.
build: build-server

package: package-server

# Build server binaries with musl and rustls for a static Linux executable.
build-server: build-frontend
    bash scripts/build-server-musl.sh

# Run server tests as musl executables; DATABASE_URL must refer to a test database.
test-server-static:
    bash scripts/build-server-musl.sh --test floppa-core floppa-server

# Explicit network smoke test: bot TLS, DNS and system trust roots, without credentials.
test-server-tls:
    bash scripts/build-server-musl.sh --tls-smoke floppa-server

# Package the statically linked server binaries and embedded admin panel.
package-server: build-server
    just _package-binaries "{{ env('FLOPPA_SERVER_BUILD_DIR', absolute_path('target/musl-server')) }}/target/x86_64-unknown-linux-musl/release"

[private]
_package-binaries binary_dir:
    #!/usr/bin/env bash
    set -euo pipefail

    rm -rf {{ release_dir }}
    mkdir -p {{ release_dir }}/{bin,migrations,systemd}
    cp "{{ binary_dir }}/floppa-daemon" "{{ binary_dir }}/floppa-server" {{ release_dir }}/bin/
    cp -r migrations/* {{ release_dir }}/migrations/
    cp config.example.toml {{ release_dir }}/
    cp systemd/*.service {{ release_dir }}/systemd/
    git rev-parse HEAD > {{ release_dir }}/REVISION
    tar -czvf floppa-vpn-release.tar.gz -C {{ release_dir }} .

# ktfmt (Kotlin formatter) — auto-downloaded on first use

ktfmt_version := "0.64"
ktfmt_jar := ".cache/ktfmt-" + ktfmt_version + "-with-dependencies.jar"
ktfmt_url := "https://repo1.maven.org/maven2/com/facebook/ktfmt/" + ktfmt_version + "/ktfmt-" + ktfmt_version + "-with-dependencies.jar"
kotlin_sources := "tauri-plugin-vpn/android/src"

[private]
ensure-ktfmt:
    @mkdir -p .cache
    @[ -f {{ ktfmt_jar }} ] || curl -sSL -o {{ ktfmt_jar }} {{ ktfmt_url }}

# Format Kotlin files
fmt-kotlin: ensure-ktfmt
    #!/usr/bin/env bash
    set -euo pipefail
    echo "ktfmt..."
    out=$(java -jar {{ ktfmt_jar }} --kotlinlang-style {{ kotlin_sources }} 2>&1) || { echo "$out"; exit 1; }

# Android Lint on the VPN plugin — the only linter that sees Android platform misuse
# (API-level guards, manifest correctness, policy-sensitive intents). ktfmt only formats.
#
# Not in ci.yml, and this is why: Gradle cannot configure the project until
# `gen/android/tauri.settings.gradle` exists. It carries absolute paths into the local cargo
# registry, so it is gitignored, and the only command that writes it is `tauri android build`.
# So the automated run lives in release.yml, right after the APK build that has already paid that
# cost. Use this recipe during development; `client-check` calls it.
lint-kotlin:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "android lint..."
    cd floppa-client/src-tauri/gen/android
    out=$(./gradlew :tauri-plugin-vpn:lintRelease --console=plain 2>&1) || { echo "$out"; exit 1; }

# Check Kotlin formatting
check-kotlin: ensure-ktfmt
    #!/usr/bin/env bash
    set -euo pipefail
    echo "ktfmt..."
    out=$(java -jar {{ ktfmt_jar }} --kotlinlang-style --set-exit-if-changed --dry-run {{ kotlin_sources }} 2>&1) || { echo "$out"; exit 1; }

# Run all checks (client + server). Use `just client-check` / `just server-check` to run one half.
check:
    @just --unstable --fmt --check
    @just client-check
    @just server-check

# Client: tauri Rust crates (fmt + clippy) + shared/client frontend + build + Android Kotlin
client-check:
    #!/usr/bin/env bash
    set -euo pipefail
    run() { local out; out=$("$@" 2>&1) || { echo "$out"; return 1; }; }
    echo "rustfmt (client crates)..."
    cargo fmt --check --manifest-path floppa-client/src-tauri/Cargo.toml
    cargo fmt --check --manifest-path tauri-plugin-vpn/Cargo.toml
    echo "clippy (client crates)..."
    cargo clippy --quiet --manifest-path floppa-client/src-tauri/Cargo.toml --all-targets -- -D warnings
    cargo clippy --quiet --manifest-path tauri-plugin-vpn/Cargo.toml --all-targets -- -D warnings
    # The Android branch of both crates is cfg-gated, so the host run above never compiles it.
    # The plugin gets its own run: as a path dependency of the client it is compiled but not linted.
    if command -v cargo-ndk >/dev/null; then
        echo "clippy (client crates, Android)..."
        cargo ndk -t arm64-v8a -t armeabi-v7a --manifest-path floppa-client/src-tauri/Cargo.toml clippy --quiet --all-targets -- -D warnings
        cargo ndk -t arm64-v8a -t armeabi-v7a --manifest-path tauri-plugin-vpn/Cargo.toml clippy --quiet --all-targets -- -D warnings
    else
        echo "clippy (client crates, Android): skipped, cargo-ndk is not installed"
    fi
    # The root workspace excludes these crates, so `just server-check`'s cargo test misses them.
    echo "tests (client crates)..."
    run cargo test --quiet --manifest-path floppa-client/src-tauri/Cargo.toml
    run cargo test --quiet --manifest-path tauri-plugin-vpn/Cargo.toml
    # `vp check` has no package filter, so it covers floppa-face too. That is cheaper than
    # arranging not to: the whole workspace takes under a second.
    echo "frontend: format + lint + types..."
    run vp check
    echo "frontend: vue type-check..."
    run vp run --filter floppa-web-shared --filter floppa-client typecheck
    echo "frontend: tests..."
    run vp test --run
    echo "floppa-client: build..."
    run vp run --filter floppa-client build
    just check-kotlin
    just lint-kotlin

# Server: workspace Rust (fmt + clippy + tests) + admin panel frontend (floppa-face)
server-check:
    #!/usr/bin/env bash
    set -euo pipefail
    run() { local out; out=$("$@" 2>&1) || { echo "$out"; return 1; }; }
    echo "rustfmt (workspace)..."
    cargo fmt --check
    echo "clippy (workspace)..."
    cargo clippy --quiet --workspace --all-targets -- -D warnings
    just machete
    echo "tests (workspace)..."
    output=$(cargo test --quiet 2>&1) || { echo "$output"; exit 1; }
    echo "frontend: format + lint + types..."
    run vp check
    echo "server frontend: vue type-check..."
    run vp run --filter floppa-face typecheck
    echo "floppa-face: build..."
    run vp run --filter floppa-face build

# Format all code (Rust + frontend + Kotlin)
fmt:
    #!/usr/bin/env bash
    set -euo pipefail
    run() { local out; out=$("$@" 2>&1) || { echo "$out"; return 1; }; }
    echo "rustfmt..."
    cargo fmt
    cargo fmt --manifest-path floppa-client/src-tauri/Cargo.toml
    cargo fmt --manifest-path tauri-plugin-vpn/Cargo.toml
    echo "frontend: format + lint..."
    run vp check --fix
    just fmt-kotlin

# Unused dependencies. One run at the root walks every Cargo.toml below it, so this covers the
# workspace as well as floppa-client/src-tauri and tauri-plugin-vpn, which the workspace excludes.
machete:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "cargo machete..."
    command -v cargo-machete >/dev/null || { echo "cargo-machete is not installed: cargo install cargo-machete"; exit 1; }
    out=$(cargo machete 2>&1) || { echo "$out"; exit 1; }

# Lint (without auto-fix): workspace + client crates + frontend
lint:
    @cargo clippy --quiet --workspace --all-targets -- -D warnings
    @cargo clippy --quiet --manifest-path floppa-client/src-tauri/Cargo.toml --all-targets -- -D warnings
    @cargo clippy --quiet --manifest-path tauri-plugin-vpn/Cargo.toml --all-targets -- -D warnings
    @vp check --no-fmt

# Prepare sqlx offline cache (requires running Postgres via DATABASE_URL)
sqlx-prepare:
    cargo sqlx prepare --workspace -- --all-targets

# Check sqlx cache matches the database (requires DATABASE_URL)
sqlx-check:
    cargo sqlx prepare --workspace --check -- --all-targets

# Clean build artifacts
clean:
    cargo clean
    rm -rf {{ release_dir }} release-vless floppa-vpn-release.tar.gz floppa-vless-release.tar.gz

# Build frontend
build-frontend:
    vp install --frozen-lockfile
    vp run --filter floppa-face build

# Real web app + API + isolated PostgreSQL. Ctrl+C stops both development servers.
dev:
    uv run --no-project python scripts/dev.py up

# Persistent local preview (Linux user systemd); uses the same port/instance env as dev.
dev-background:
    uv run --no-project python scripts/dev.py background

dev-stop:
    uv run --no-project python scripts/dev.py stop

dev-status:
    uv run --no-project python scripts/dev.py status

# Real API + database, for multiple frontend worktrees or browser tests.
dev-api:
    uv run --no-project python scripts/dev.py api

# Additional frontend using the local API (e.g. just dev-frontend 5181 in a worktree).
dev-frontend port="5173":
    cd floppa-face && FLOPPA_LOCAL_DEV=1 FLOPPA_DEV_API=http://127.0.0.1:{{ env('FLOPPA_DEV_API_PORT', '3100') }} vp dev --host 127.0.0.1 --port {{ port }} --strictPort

# Stop the local database container, retaining its volume. Stop `just dev` first.
dev-down:
    uv run --no-project python scripts/dev.py down

# Recreate only this checkout's local database and seed it. Stop `just dev` first.
dev-reset:
    uv run --no-project python scripts/dev.py reset

frontend-browser-install:
    cd floppa-face && vpx playwright install chromium

# Real API/DB regression tests, in a separate local instance.
frontend-e2e:
    cd floppa-face && vpx playwright test

# Regenerate the API clients — TypeScript and Rust — from the server's own annotations
openapi:
    cargo run -p floppa-server -- --openapi > floppa-web-shared/openapi.json
    cd floppa-web-shared && vp exec openapi-ts
    cargo run -p xtask -- api-types

# Client dev run with the MCP bridge, so an agent can drive the UI instead of aiming at pixels.
#
# Two things the ordinary dev run does not have, both off by default and both needed together:
# the `mcp-bridge` feature compiles the plugin in, and the config overlay turns on
# `withGlobalTauri`, which the bridge needs to reach the webview. `withGlobalTauri` lives in an
# overlay rather than the real config because it exposes `window.__TAURI__` to the page, and a
# release build has no reason to.
# Give the dev build the real icon in the task bar and window decoration.
#
# A packaged install gets this from the package. A dev run has no desktop entry at all, so both
# fall back to a generic icon; this writes the mapping by hand, pointing at the icon in the repo.
#
# The file name is not cosmetic. A window's icon is resolved two different ways on KDE/Wayland:
# the task bar matches `StartupWMClass` against the app id, while the window decoration looks for
# the desktop file whose *name* is the app id. Ours is `floppa-client` — the binary name, which is
# what GTK reports while `enableGtkAppId` is off — so the file has to be `floppa-client.desktop`
# or the title bar keeps the generic icon while the task bar shows the right one.
#
# `NoDisplay=true` keeps it out of the application menu: it is an icon mapping, not an install.
# Undo with `rm ~/.local/share/applications/floppa-client.desktop`.
[doc("Install a desktop entry so the dev build shows its own icon")]
dev-icon:
    #!/usr/bin/env bash
    set -euo pipefail
    dir="$HOME/.local/share/applications"
    mkdir -p "$dir"
    cat > "$dir/floppa-client.desktop" <<EOF
    [Desktop Entry]
    Type=Application
    Name=Floppa VPN (dev)
    Comment=Development build of the Floppa VPN client
    Exec={{ justfile_directory() }}/floppa-client/src-tauri/target/debug/floppa-client
    Icon={{ justfile_directory() }}/floppa-client/src-tauri/icons/128x128.png
    StartupWMClass=floppa-client
    NoDisplay=true
    Terminal=false
    EOF
    sed -i 's/^    //' "$dir/floppa-client.desktop"
    update-desktop-database "$dir" 2>/dev/null || true
    echo "wrote $dir/floppa-client.desktop"

[doc("Client dev run with the MCP bridge (agent-drivable UI)")]
dev-mcp:
    cd floppa-client && vp exec tauri dev --features mcp-bridge --config src-tauri/tauri.mcp.conf.json

# Regenerate tauri-specta bindings (no running app needed)
bindings:
    cargo run --manifest-path floppa-client/src-tauri/Cargo.toml --example export_bindings

android_apk := "floppa-client/src-tauri/gen/android/app/build/outputs/apk/universal/release/app-universal-release.apk"
android_pkg := "dev.okhsunrog.floppa_vpn"

# Optional: set ADB_DEVICE env var or pass device=SERIAL to target a specific device

adb_cmd := if env("ADB_DEVICE", "") != "" { "adb -s " + env("ADB_DEVICE", "") } else { "adb" }

# Build one Android APK containing ARM32 and ARM64 libraries
build-android:
    cd floppa-client && vpx tauri android build --target aarch64 armv7 --apk

# Build and install Android APK on connected device
deploy-android device="": build-android
    {{ if device != "" { "adb -s " + device } else { adb_cmd } }} install -r {{ android_apk }}

# Start the Android app
app-start device="":
    {{ if device != "" { "adb -s " + device } else { adb_cmd } }} shell am start -n {{ android_pkg }}/.MainActivity

# Stop the Android app
app-stop device="":
    {{ if device != "" { "adb -s " + device } else { adb_cmd } }} shell am force-stop {{ android_pkg }}

# Restart the Android app
app-restart device="": (app-stop device) (app-start device)

# Show app logs (FloppaVPN tag, filtered by app PID)
app-logs device="":
    #!/usr/bin/env bash
    set -euo pipefail
    ADB="{{ if device != "" { "adb -s " + device } else { adb_cmd } }}"
    pid=$($ADB shell pidof {{ android_pkg }} 2>/dev/null || true)
    if [ -z "$pid" ]; then
        echo "App not running, showing recent logs..."
        $ADB logcat -d -s FloppaVPN | tail -50
    else
        echo "App PID: $pid"
        $ADB logcat -d --pid="$pid" -s FloppaVPN | tail -80
    fi

# Deploy, restart, and show logs
deploy-android-test device="": (deploy-android device) (app-restart device)
    #!/usr/bin/env bash
    set -euo pipefail
    ADB="{{ if device != "" { "adb -s " + device } else { adb_cmd } }}"
    sleep 3
    pid=$($ADB shell pidof {{ android_pkg }} 2>/dev/null || true)
    if [ -z "$pid" ]; then
        echo "App failed to start!"
        $ADB logcat -d -s FloppaVPN | tail -30
        exit 1
    fi
    echo "App PID: $pid"
    $ADB logcat -d --pid="$pid" | grep "FloppaVPN" | tail -50

# Split rules are optional — `just vpn-connect exclude com.foo,com.bar`, `just vpn-connect all` —
# and apply to the tunnel this starts, or to one already running. They are not the app's own
# setting: the next connect made from the app applies the app's rules again.

[doc("Connect the tunnel on the device, and wait for it to settle")]
vpn-connect split="" apps="" device="": (_vpn-request "CONNECT" split apps device)

# Disconnect the tunnel on the device, and wait for it to settle
vpn-disconnect device="": (_vpn-request "DISCONNECT" "" "" device)

# What the tunnel on the device is doing: off, busy or connected
vpn-status device="": (_vpn-request "STATUS" "" "" device)

# The split rules the last successful connect used: `all`, or `exclude:com.foo,com.bar`
vpn-split device="": (_vpn-request "SPLIT" "" "" device)

# The shared half of the three above. One ordered broadcast to AdbControlReceiver: `data=` is the
# answer (the phase, or why not), `result=` is 0 when the tunnel is in the state that was asked
# for, and this recipe exits with the same verdict. See AdbControl.kt for what the words mean.
[private]
_vpn-request what split="" apps="" device="":
    #!/usr/bin/env bash
    set -euo pipefail
    ADB="{{ if device != "" { "adb -s " + device } else { adb_cmd } }}"
    extras=()
    if [ -n "{{ split }}" ]; then extras+=(--es split "{{ split }}"); fi
    if [ -n "{{ apps }}" ]; then extras+=(--es apps "{{ apps }}"); fi
    # FLAG_INCLUDE_STOPPED_PACKAGES: a freshly installed or force-stopped app receives nothing
    # without it, which is exactly the state a CI run starts from.
    out=$($ADB shell am broadcast -f 0x01000000 \
        -n {{ android_pkg }}/dev.okhsunrog.floppavpn.vpn.AdbControlReceiver \
        -a dev.okhsunrog.floppavpn.adb.{{ what }} "${extras[@]+"${extras[@]}"}" 2>&1)
    data=$(printf '%s' "$out" | sed -n 's/.*data="\([^"]*\)".*/\1/p')
    code=$(printf '%s' "$out" | sed -n 's/.*result=\(-\?[0-9]*\).*/\1/p')
    if [ -z "$data" ]; then
        echo "no answer from the device:" >&2
        printf '%s\n' "$out" >&2
        exit 1
    fi
    echo "$data"
    [ "$code" = "0" ]

# Onyx Boox only: read (`just boox-eac`) or change (`just boox-eac set enable=false fullPMAccess=true`)
# this app's Onyx "App Optimization" config through the oec_service binder — the EinkWise panel
# does not reach the store the boot-time cull reads. Why and what the fields mean:
# scripts/boox/OecTool.java and docs/ANDROID-TUNNEL-PROCESS.md, "Boot on an Onyx Boox".
boox-eac mode="get" *flags="":
    #!/usr/bin/env bash
    set -euo pipefail
    sdk="${ANDROID_HOME:-$HOME/Android/Sdk}"
    platform=$(ls -d "$sdk"/platforms/android-* | sort -V | tail -1)
    d8=$(ls "$sdk"/build-tools/*/d8 | sort -V | tail -1)
    out=$(mktemp -d)
    trap 'rm -rf "$out"' EXIT
    javac --release 11 -Xlint:-options -cp "$platform/android.jar" -d "$out" scripts/boox/OecTool.java
    "$d8" --release --lib "$platform/android.jar" --output "$out" "$out/OecTool.class" 2>/dev/null
    {{ adb_cmd }} push "$out/classes.dex" /data/local/tmp/oectool.dex >/dev/null 2>&1
    {{ adb_cmd }} shell CLASSPATH=/data/local/tmp/oectool.dex app_process /system/bin OecTool {{ mode }} {{ android_pkg }} {{ flags }}

# Run VPN integration tests (requires Docker + tests/integration/.env)
test-integration: build-cli
    cd tests/integration && uv run pytest -v

# Run speed limit integration tests (requires Docker, runs locally)
test-speed-limit:
    cd tests/integration && uv run pytest test_speed_limit.py -v -s

# Build the floppa command-line client
build-cli:
    cargo build --release -p floppa -p floppa-network-helper

# Build floppa-vless binary in release mode
build-vless:
    bash scripts/build-server-musl.sh floppa-vless

# Create deployment archive for floppa-vless (runs on the Moscow VPS behind HAProxy)
package-vless: build-vless
    #!/usr/bin/env bash
    set -euo pipefail

    rm -rf release-vless
    mkdir -p release-vless/{bin,systemd}

    cp "{{ env('FLOPPA_SERVER_BUILD_DIR', absolute_path('target/musl-server')) }}/target/x86_64-unknown-linux-musl/release/floppa-vless" release-vless/bin/
    cp systemd/floppa-vless.service release-vless/systemd/
    git rev-parse HEAD > release-vless/REVISION

    tar -czvf floppa-vless-release.tar.gz -C release-vless .

    echo "Created floppa-vless-release.tar.gz"
    echo "Contents:"
    tar -tzvf floppa-vless-release.tar.gz

# Deploy to Moscow VPS via Ansible (builds, packages, then deploys).
# Includes the network role so AmneziaWG's firewall port, NAT and tunnel routing are applied.
deploy: package-server package-vless
    cd ../cloud-forge && ansible-playbook site-moscow.yml --tags floppa,network -e "floppa_vless_release_archive={{ absolute_path('floppa-vless-release.tar.gz') }}" -e "floppa_release_archive={{ absolute_path('floppa-vpn-release.tar.gz') }}"

# Update only the API/admin panel and daemon, using an archive from this checkout.
# Other protocol, network and release-mirror roles are left for the full deploy recipe.
deploy-server: package-server
    cd ../cloud-forge && ansible-playbook site-moscow.yml --tags floppa-vpn -e "floppa_release_archive={{ absolute_path('floppa-vpn-release.tar.gz') }}"

# Update the Moscow VLESS proxy with the static binary from this checkout.
deploy-vless: package-vless
    cd ../cloud-forge && ansible-playbook site-moscow.yml --tags floppa-vless -e "floppa_vless_release_archive={{ absolute_path('floppa-vless-release.tar.gz') }}"

# Deploy to Europe VPS via Ansible (builds, packages, then deploys).
# Includes the network role so the AmneziaWG subnet gets exit NAT (masquerade). The floppa_vless
# role is disabled there (floppa-vless runs on Moscow — the `floppa` tag of `just deploy`), so this
# is mostly the network half; the archive is still built in case it is ever enabled.
deploy-europe: package-vless
    cd ../cloud-forge && ansible-playbook site-europe.yml --tags floppa-vless,network

# Dedicated Foldfin node artifact using the locked Git protocol dependency.
build-foldfin-server:
    bash scripts/build-server-musl.sh floppa-foldfin

package-foldfin-server: build-foldfin-server
    mkdir -p release-foldfin/bin release-foldfin/systemd release-foldfin/deploy
    cp "{{ env('FLOPPA_SERVER_BUILD_DIR', absolute_path('target/musl-server')) }}/target/x86_64-unknown-linux-musl/release/floppa-foldfin" release-foldfin/bin/
    cp systemd/floppa-foldfin.service release-foldfin/systemd/
    cp floppa-foldfin/deploy/* scripts/foldfin-install-certificate.sh release-foldfin/deploy/
    git rev-parse HEAD > release-foldfin/REVISION
    cargo tree --locked -p foldfin --depth 0 --prefix none | sed -n 's/.*[?]rev=\([0-9a-f]*\).*/\1/p' > release-foldfin/FOLDFIN_REVISION
    test "$(wc -c < release-foldfin/FOLDFIN_REVISION)" -eq 41
    tar -czf floppa-foldfin-release.tar.gz -C release-foldfin .

# Build incremental Linux packages without touching the running tunnel.
local-build:
    bash scripts/local-update.sh build

# Install the local packages through the Framework NixOS rebuild workflow.
local-update:
    bash scripts/local-update.sh switch
