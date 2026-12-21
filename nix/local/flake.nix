# Staged by scripts/local-update.sh with just the three binaries and their resources.
{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/@revision@";
  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      inherit (pkgs) lib;
      guiVersion = lib.removeSuffix "\n" (builtins.readFile ./version);
      # Desktop version bumps should not change the service's ExecStart.
      version = "local";
      # A GUI rebuild must not change the service unit or the helper path.
      source =
        name:
        builtins.path {
          path = ./. + "/${name}";
          inherit name;
        };
      binary =
        name: inputs: install:
        pkgs.stdenvNoCC.mkDerivation {
          pname = "floppa-local-${name}";
          version = if name == "gui" then guiVersion else version;
          src = source name;
          allowSubstitutes = false;
          nativeBuildInputs = [ pkgs.autoPatchelfHook ];
          buildInputs = [ pkgs.stdenv.cc.cc.lib ] ++ inputs;
          installPhase = ''
            mkdir -p "$out"
            cp -r . "$out/"
            chmod -R u+w "$out"
            ${install}
          '';
        };
      resources = binary "helper" [ ] ''
        helper="$out/lib/floppa-vpn/floppa-network-helper-v2"
        substituteInPlace "$out/share/polkit-1/actions/dev.okhsunrog.floppa-vpn.network-v2.policy" \
          --replace-fail /usr/lib/floppa-vpn/floppa-network-helper-v2 "$helper"
      '';
      common = import ./common.nix {
        inherit
          lib
          pkgs
          version
          resources
          ;
      };
      guiInputs = [
        pkgs.openssl
        pkgs.gtk3
        pkgs.webkitgtk_4_1
      ];
    in
    {
      packages.${system} = {
        tools = pkgs.writeText "floppa-local-tools" (
          builtins.toJSON {
            make = pkgs.gnumake;
            webkit = pkgs.webkitgtk_4_1.dev;
            helperPath = lib.makeBinPath [
              pkgs.iproute2
              pkgs.nftables
              pkgs.systemd
            ];
          }
        );
        cli = pkgs.callPackage ./wrap-cli.nix {
          inherit common version;
          unwrapped = binary "cli" [ pkgs.openssl ] "";
        };
        gui = pkgs.callPackage ./wrap-gui.nix {
          inherit common;
          version = guiVersion;
          buildInputs = guiInputs;
          unwrapped = binary "gui" guiInputs "";
        };
      };
      nixosModules.default = {
        # Carry exactly the staged input with this generation, including on rollback.
        environment.etc."floppa-local".source = self.outPath;
        imports = [
          (import ./module.nix {
            inherit self;
            tmpfiles = ./cli/lib/tmpfiles.d/floppa-vpn.conf;
          })
        ];
      };
    };
}
