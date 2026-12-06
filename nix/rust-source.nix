{
  pkgs,
  craneLib,
  manifests,
  code,
}:
let
  # Cargo still needs every workspace member for metadata/lock validation. Stub
  # unused members instead of making client builds depend on server source code.
  skeleton = craneLib.mkDummySrc { src = manifests; };
in
pkgs.runCommand "source" { } ''
  mkdir -p "$out"
  cp -r ${skeleton}/. "$out/"
  chmod -R u+w "$out"
  cp -r ${code}/. "$out/"

  # A stubbed member keeps its real manifest next to crane's empty sources, so Cargo's
  # unused_dependencies lint reports every dependency it lists (a stub build.rs uses none of its
  # build-dependencies either). Silenced for stubs only; a member with a lints table of its own
  # is left alone, since adding a second one would not parse.
  for manifest in "$out"/*/Cargo.toml; do
    member="$(basename "$(dirname "$manifest")")"
    if [ ! -e "${code}/$member/src" ] && [ ! -e "${code}/$member/build.rs" ] \
      && ! grep -q '^\[lints' "$manifest"; then
      printf '\n[lints.cargo]\nunused_dependencies = "allow"\n' >> "$manifest"
    fi
  done
''
