#!/usr/bin/env bash
# Keep Cargo's incremental state outside Nix. Only immutable copies enter NixOS.
set -euo pipefail
cd "$(dirname "$0")/.."
case ${1:-} in
    build|switch) action=$1 ;;
    *) echo "Usage: $0 build|switch" >&2; exit 2 ;;
esac
base="$PWD/target/local-update"
stage="$base/flake"
mkdir -p "$stage"
exec 9>"$base/update.lock"
flock -n 9 || { echo 'Another local update is running.' >&2; exit 1; }

digest() {
    find "$@" -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum | sha256sum
}
# Each output link is also a GC root. Reject stale or manually retargeted links.
package() {
    local name=$1 key=$2 link="$base/$1"
    if [[ -L $link && -e $link && -s $link.key &&
        "$(cat "$link.key")" == "$key $(readlink "$link")" ]]; then
        echo "Nix package unchanged: $name"
        return
    fi
    nix build "$flake#$name" -o "$link"
    echo "$key $(readlink "$link")" > "$link.key"
}

# Use the same GTK, WebKit and runtime tools as the Framework app packages.
rev=$(jq -er '.nodes[.nodes[.root].inputs["nixpkgs-apps"]].locked.rev | select(test("^[a-f0-9]{40}$"))' /etc/nixos/flake.lock)
sed "s/@revision@/$rev/" nix/local/flake.nix > "$stage/flake.nix"
cp nix/{module,common,wrap-cli,wrap-gui}.nix "$stage/"
flake="path:$stage"
package tools "$(digest "$stage/flake.nix")"
make_dir=$(jq -er .make "$base/tools")
export PATH="$make_dir/bin:$PATH"
webkit=$(jq -er .webkit "$base/tools")
pc_dirs=$(nix-store -qR "$webkit" | awk '{print $0"/lib/pkgconfig"; print $0"/share/pkgconfig"}' |
    while read -r dir; do if [[ -d $dir ]]; then echo "$dir"; fi; done | paste -sd:)
export PKG_CONFIG_PATH="$pc_dirs"
pkg-config --exists --print-errors gtk+-3.0 webkit2gtk-4.1

# Include untracked source files and deletions. The digest never stores .env contents.
shopt -s nullglob
deps=$(digest bun.lock package.json floppa-*/package.json)
if [[ ! -x node_modules/.bin/vp || ! -d floppa-client/node_modules ||
      $deps != "$(cat "$base/deps" 2>/dev/null || true)" ]]; then
    vp install --frozen-lockfile
    echo "$deps" > "$base/deps"
fi
frontend_key() {
    local files=(floppa-client/{src,public,scripts,src-tauri/tauri.conf.json5} floppa-web-shared/{src,vite}
        floppa-client/{*.html,*.ts,*.json,.env*} vite.config.ts)
    { echo "$deps"; printf '%s\n' "${VITE_API_URL-}" "${NODE_ENV-}"
      digest "${files[@]}"; } | sha256sum
}
if [[ ! -f floppa-client/dist/index.html || ! -s $base/frontend ||
    $(frontend_key) != "$(head -1 "$base/frontend")" ||
    $(digest floppa-client/dist) != "$(tail -1 "$base/frontend")" ]]; then
    (cd floppa-client && vp run sync-version && vp build)
    { frontend_key; digest floppa-client/dist; } > "$base/frontend.new"
    mv "$base/frontend.new" "$base/frontend"
else
    echo 'Frontend unchanged'
fi

export FLOPPA_PACKAGED_LAYOUT=relative-v2
helper_path=$(jq -er .helperPath "$base/tools")
build=(cargo build --config "$PWD/nix/local/profile.toml" --locked --profile local)
FLOPPA_HELPER_PATH="$helper_path" "${build[@]}" -p floppa -p floppa-network-helper
"${build[@]}" --manifest-path floppa-client/src-tauri/Cargo.toml --features tauri/custom-protocol --bin floppa-client

# Stage each output separately. No checkout, mutable executable or credentials in the flake.
# The stage contains only generated files. Drop units or resources removed upstream.
rm -rf -- "$stage/cli" "$stage/gui" "$stage/helper"
install -Dm755 target/local/floppa "$stage/cli/bin/floppa"
mkdir -p "$stage/cli/lib/systemd/system"
cp floppa/resources/systemd/* "$stage/cli/lib/systemd/system/"
cp -r floppa/resources/{sysusers.d,tmpfiles.d} "$stage/cli/lib/"
install -Dm755 target/local/floppa-network-helper "$stage/helper/lib/floppa-vpn/floppa-network-helper-v2"
install -Dm644 floppa-vpn-core/resources/linux/dev.okhsunrog.floppa-vpn.policy \
    "$stage/helper/share/polkit-1/actions/dev.okhsunrog.floppa-vpn.network-v2.policy"
install -Dm755 floppa-client/src-tauri/target/local/floppa-client "$stage/gui/bin/floppa-client"
install -Dm644 floppa-client/src-tauri/icons/128x128.png "$stage/gui/share/icons/hicolor/128x128/apps/floppa-client.png"
desktop="$stage/gui/share/applications/floppa-client.desktop"
install -Dm644 floppa-client/src-tauri/linux/floppa-client.desktop "$desktop"
sed -i '/NoDisplay=true/d' "$desktop"
sed -n 's/^version = "\([^"]*\)"$/\1/p' floppa-client/src-tauri/Cargo.toml > "$stage/version"
test -s "$stage/version"
shared=$(digest "$stage"/*.nix "$stage/flake.lock" "$stage/helper" "$stage/version")
package cli "$shared $(digest "$stage/cli")"
package gui "$shared $(digest "$stage/gui")"
if [[ $action == build ]]; then exit 0; fi

# framework-rebuild handles the active desktop, module signing and system generations.
if [[ -d /run/current-system/etc/floppa-local &&
      $(readlink -f /run/current-system/sw/bin/floppa) == "$(readlink -f "$base/cli/bin/floppa")" &&
      $(readlink -f /run/current-system/sw/bin/floppa-client) == "$(readlink -f "$base/gui/bin/floppa-client")" ]] && diff -qr "$stage" /run/current-system/etc/floppa-local >/dev/null; then
    echo 'These packages are already active.'
    exit 0
fi
framework-rebuild switch -- --override-input floppa-vpn "$flake"
echo 'Local packages activated. Quit the old GUI from the tray and reopen it.'
