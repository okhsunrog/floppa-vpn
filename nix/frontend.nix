{
  lib,
  stdenv,
  bun,
  cacert,
  nodejs_24,
  autoPatchelfHook,
  xz,
  src,
  bun2nix,
  # null keeps the production server from floppa-client/src/config.ts.
  apiUrl ? null,
}:
let
  dependencies = bun2nix.fetchBunDeps {
    # Workspaces are supplied by src, not downloaded dependencies. Excluding
    # them keeps their source edits out of the external dependency cache.
    bunNix =
      {
        fetchurl,
        fetchgit,
        fetchFromGitHub,
        ...
      }:
      import ./bun.nix {
        inherit fetchurl fetchgit fetchFromGitHub;
        copyPathToStore = _: null;
      };
    patchShebangs = false;
  };
in
stdenv.mkDerivation {
  pname = "floppa-frontend";
  version =
    (builtins.fromTOML (builtins.readFile "${src}/floppa-client/src-tauri/Cargo.toml")).package.version;
  inherit src;
  nativeBuildInputs = [
    nodejs_24
    bun2nix.hook
    bun
    autoPatchelfHook
  ];
  # xz: the Tauri CLI's native module links liblzma (its bundler compresses packages). Nothing here
  # runs the CLI, but autoPatchelf patches every native module in node_modules.
  buildInputs = [
    stdenv.cc.cc.lib
    xz
  ];
  # Bun's lock includes optional musl binaries as well as glibc binaries.
  # They are never selected on this glibc platform.
  autoPatchelfIgnoreMissingDeps = [ "libc.musl-x86_64.so.1" ];
  env = {
    SSL_CERT_FILE = "${cacert}/etc/ssl/certs/ca-bundle.crt";
  }
  // lib.optionalAttrs (apiUrl != null) { VITE_API_URL = apiUrl; };
  bunDeps = dependencies;
  bunInstallFlags = [
    "--frozen-lockfile"
    "--linker=isolated"
    "--backend=copyfile"
  ];
  dontRunLifecycleScripts = true;
  dontUseBunPatch = true;
  dontUseBunBuild = true;
  dontUseBunCheck = true;
  dontUseBunInstall = true;
  dontConfigure = true;
  buildPhase = ''
    export HOME="$TMPDIR"
    chmod -R u+w .
    patchShebangs node_modules
    autoPatchelf node_modules
    export PATH="$PWD/node_modules/.bin:$PATH"
    cd floppa-client
    vp run sync-version
    vp build
  '';
  installPhase = ''cp -a dist "$out"'';
  passthru.bunDependencies = dependencies;
}
