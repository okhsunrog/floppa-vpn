{
  lib,
  pkgs,
  craneLib,
  pkg-config,
  runtime,
  src,
  manifestSrc,
  resourceSrc,
  frontendSrc,
  bun2nix,
  version,
  apiUrl ? null,
}:
let
  common = import ./common.nix {
    inherit
      lib
      pkgs
      runtime
      resourceSrc
      craneLib
      version
      ;
  };
  frontend = pkgs.buildPackages.callPackage ./frontend.nix {
    src = frontendSrc;
    inherit apiUrl;
    inherit bun2nix;
  };
  lock = builtins.toFile "floppa-gui-Cargo.lock" (
    builtins.unsafeDiscardStringContext (
      builtins.readFile "${manifestSrc}/floppa-client/src-tauri/Cargo.lock"
    )
  );
  args = {
    pname = "floppa-client";
    inherit src version;
    strictDeps = true;
    cargoExtraArgs = "--locked --manifest-path floppa-client/src-tauri/Cargo.toml --bin floppa-client --features tauri/custom-protocol";
    # Cargo's nested workspace and Crane must use the same artifact directory.
    env.CARGO_TARGET_DIR = "target";
    # Releases keep the fat single-unit LTO from Cargo.toml. For Nix, thin LTO
    # over 16 units builds the final crate several times faster on all cores.
    env.CARGO_PROFILE_RELEASE_LTO = "thin";
    env.CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "16";
    cargoVendorDir = import ./vendor.nix {
      inherit craneLib;
      cargoLock = lock;
    };
    nativeBuildInputs = [ pkg-config ];
    buildInputs = with runtime; [
      openssl
      gtk3
      webkitgtk_4_1
    ];
    doCheck = false;
  };
  cargoArtifacts = import ./dependencies.nix {
    inherit
      lib
      craneLib
      manifestSrc
      args
      ;
    gui = true;
  };
  unwrapped = craneLib.buildPackage (
    args
    // {
      inherit cargoArtifacts;
      postPatch = "cp -a ${frontend} floppa-client/dist";
      env =
        args.env
        // common.env
        // {
          TAURI_CONFIG = builtins.toJSON { build.frontendDist = "../dist"; };
        };
      # Crane's automatic installer runs metadata in the root workspace, whose
      # lock differs from this standalone GUI workspace's lock.
      doNotPostBuildInstallCargoBinaries = true;
      # A cross build puts the binary under the target triple.
      installPhaseCommand = "install -Dm755 target/${
        lib.optionalString (
          pkgs.stdenv.buildPlatform != pkgs.stdenv.hostPlatform
        ) "${pkgs.stdenv.hostPlatform.rust.rustcTarget}/"
      }release/floppa-client $out/bin/floppa-client";
      postInstall = ''
        install -Dm644 floppa-client/src-tauri/icons/128x128.png $out/share/icons/hicolor/128x128/apps/floppa-client.png
        install -Dm644 floppa-client/src-tauri/linux/floppa-client.desktop $out/share/applications/floppa-client.desktop
        sed -i '/NoDisplay=true/d' $out/share/applications/floppa-client.desktop
      '';
      meta = {
        description = "Floppa VPN desktop client";
        mainProgram = "floppa-client";
        license = lib.licenses.gpl3Plus;
        platforms = [
          "x86_64-linux"
          "aarch64-linux"
        ];
      };
    }
  );
in
# The wrapper only copies and wraps the compiled program, so it is built with the target's own
# set: cross-building its hooks would compile GTK and GLib for the target from source.
runtime.callPackage ./wrap-gui.nix {
  inherit common version unwrapped;
  inherit (args) buildInputs;
  extraAttrs = { inherit frontend cargoArtifacts; };
}
