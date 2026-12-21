{
  lib,
  pkgs,
  craneLib,
  pkg-config,
  runtime,
  src,
  manifestSrc,
  resourceSrc,
  version,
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
  args = {
    pname = "floppa";
    inherit src version;
    strictDeps = true;
    cargoExtraArgs = "--locked -p floppa";
    cargoVendorDir = import ./vendor.nix {
      inherit craneLib;
      cargoLock = "${manifestSrc}/Cargo.lock";
    };
    nativeBuildInputs = [ pkg-config ];
    buildInputs = [ runtime.openssl ];
  };
  cargoArtifacts = import ./dependencies.nix {
    inherit
      lib
      craneLib
      manifestSrc
      args
      ;
  };
  unwrapped = craneLib.buildPackage (
    args
    // {
      inherit cargoArtifacts;
      inherit (common) env;
      postInstall = ''
        mkdir -p $out/lib/systemd/system $out/lib/sysusers.d $out/lib/tmpfiles.d
        cp floppa/resources/systemd/* $out/lib/systemd/system/
        cp floppa/resources/sysusers.d/* $out/lib/sysusers.d/
        cp floppa/resources/tmpfiles.d/* $out/lib/tmpfiles.d/
      '';
      meta = {
        description = "Floppa VPN CLI and tunnel service";
        mainProgram = "floppa";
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
runtime.callPackage ./wrap-cli.nix {
  inherit common version unwrapped;
  extraAttrs = { inherit cargoArtifacts; };
}
