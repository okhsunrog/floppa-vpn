{
  pkgs,
  lib,
  makeBinaryWrapper,
  desktop-file-utils,
  wrapGAppsHook3,
  buildInputs,
  common,
  version,
  unwrapped,
  extraAttrs ? { },
}:
pkgs.stdenvNoCC.mkDerivation {
  pname = "floppa-client";
  inherit version;
  dontUnpack = true;
  strictDeps = true;
  nativeBuildInputs = [
    wrapGAppsHook3
    makeBinaryWrapper
  ];
  inherit buildInputs;
  installPhase = ''
    runHook preInstall
    mkdir -p "$out"
    cp -r ${unwrapped}/. "$out/"
    chmod -R u+w "$out"
    mkdir -p "$out/nix-support"
    ln -s ${unwrapped} "$out/nix-support/unwrapped"
    ${common.installResources}
    # Tauri registers floppa:// links at runtime with update-desktop-database.
    gappsWrapperArgs+=(--prefix PATH : '${common.runtimePath}:${
      lib.makeBinPath [ desktop-file-utils ]
    }')
    runHook postInstall
  '';
  passthru = extraAttrs // {
    inherit unwrapped;
    inherit (common) resources;
  };
  inherit (unwrapped) meta;
}
