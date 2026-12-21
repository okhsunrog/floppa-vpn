{
  pkgs,
  makeBinaryWrapper,
  common,
  version,
  unwrapped,
  extraAttrs ? { },
}:
pkgs.stdenvNoCC.mkDerivation {
  pname = "floppa";
  inherit version;
  dontUnpack = true;
  strictDeps = true;
  nativeBuildInputs = [ makeBinaryWrapper ];
  installPhase = ''
    runHook preInstall
    mkdir -p "$out"
    # Copy, not a symlink: current_exe must point into this assembled package.
    cp -r ${unwrapped}/. "$out/"
    chmod -R u+w "$out"
    # Retain the compiled output across GC, so a helper-only update only repacks.
    mkdir -p "$out/nix-support"
    ln -s ${unwrapped} "$out/nix-support/unwrapped"
    ${common.installResources}
    substituteInPlace $out/lib/systemd/system/*.service --replace-fail /usr/bin/floppa "$out/bin/floppa"
    wrapProgram $out/bin/floppa --prefix PATH : '${common.runtimePath}'
    runHook postInstall
  '';
  passthru = extraAttrs // {
    inherit unwrapped;
    inherit (common) resources;
  };
  inherit (unwrapped) meta;
}
