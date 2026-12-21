{
  description = "Floppa VPN Linux packages and NixOS integration";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  inputs.crane.url = "github:ipetkov/crane";
  inputs.bun2nix.url = "github:nix-community/bun2nix";
  inputs.bun2nix.inputs.nixpkgs.follows = "nixpkgs";
  # The Rust toolchain. Nixpkgs ships a new rustc weeks after it is released, and the channel
  # pinned in rust-toolchain.toml — which rustup and CI follow, and which every crate's
  # rust-version names — must not wait for that.
  inputs.rust-overlay.url = "github:oxalica/rust-overlay";
  inputs.rust-overlay.inputs.nixpkgs.follows = "nixpkgs";
  outputs =
    {
      self,
      nixpkgs,
      crane,
      bun2nix,
      rust-overlay,
    }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      sources = import ./nix/sources.nix {
        inherit (nixpkgs) lib;
        src = self;
      };
      version =
        (builtins.fromTOML (builtins.readFile "${self}/floppa-client/src-tauri/Cargo.toml"))
        .package.version;
      # The channel rustup uses, so a Nix build compiles with the same rustc as everything else.
      # `minimal` (rustc, cargo, std): the packages need neither clippy and rustfmt nor the
      # Android targets the file also lists.
      rustChannel =
        (builtins.fromTOML (builtins.readFile "${self}/rust-toolchain.toml")).toolchain.channel;
      # Crane's dummy sources replace the crates a build does not compile with an empty `main`
      # and strip their manifests, so Cargo's manifest lints find every dependency of a stub
      # unused and the `[workspace.package]` fields the stripped members inherited unread.
      # Silenced in those generated manifests only: the real ones keep both lints.
      stubLints = {
        unused_dependencies = "allow";
        unused_workspace_package_fields = "allow";
      };
      quietStubLints =
        manifest:
        # A member with `lints.workspace = true` may not add tables of its own; it inherits the
        # root's, which the next branch covers.
        if manifest ? package && !(manifest.lints.workspace or false) then
          manifest
          // {
            lints = (manifest.lints or { }) // {
              cargo = stubLints;
            };
          }
        else if manifest ? workspace then
          manifest
          // {
            workspace = manifest.workspace // {
              lints = (manifest.workspace.lints or { }) // {
                cargo = stubLints;
              };
            };
          }
        else
          manifest;
      mkPackages =
        pkgs: kind:
        let
          # A function of `p` rather than a toolchain, so crane can splice it when cross-compiling,
          # and built on whatever `pkgs` the caller passed (lib.mkCli / lib.mkClient take theirs).
          craneLib =
            ((crane.mkLib pkgs).overrideToolchain (
              p: (rust-overlay.lib.mkRustBin { } p).stable.${rustChannel}.minimal
            )).overrideScope
              (
                _: previous: {
                  cleanCargoToml = input: quietStubLints (previous.cleanCargoToml input);
                }
              );
          manifestSrc = sources.${kind + "Manifests"};
        in
        {
          inherit craneLib manifestSrc;
          src = import ./nix/rust-source.nix {
            inherit pkgs craneLib;
            manifests = manifestSrc;
            code = sources.${kind + "Code"};
          };
          resourceSrc = import ./nix/rust-source.nix {
            inherit pkgs craneLib;
            manifests = sources.cliManifests;
            code = sources.resources;
          };
          inherit version;
        };
    in
    {
      packages.${system} = {
        default = self.packages.${system}.cli;
        cli = self.lib.mkCli { inherit pkgs; };
        gui = self.lib.mkClient { inherit pkgs; };
        bun2nix = bun2nix.packages.${system}.default;
      };
      # runtime: the package set whose libraries and tools the result uses on the device. It
      # differs from pkgs only for a cross build (pkgs = pkgsCross.*, runtime = the target's
      # native set), so the compiler runs on the build machine while the libraries are the
      # target's own, cached store paths.
      lib.mkCli =
        {
          pkgs,
          runtime ? pkgs,
        }:
        pkgs.callPackage ./nix/cli.nix ((mkPackages pkgs "cli") // { inherit runtime; });
      lib.mkClient =
        # apiUrl overrides the production server for another deployment.
        {
          pkgs,
          runtime ? pkgs,
          apiUrl ? null,
        }:
        pkgs.callPackage ./nix/client.nix (
          (mkPackages pkgs "gui")
          // {
            inherit apiUrl runtime;
            frontendSrc = sources.frontend;
            # The frontend is built on the build machine; its output does not depend on the target.
            bun2nix = bun2nix.packages.${pkgs.stdenv.buildPlatform.system}.default;
          }
        );
      checks.${system} = {
        inherit (self.packages.${system}) gui;
        service = import ./nix/test.nix { inherit pkgs self; };
      };
      nixosModules.default = import ./nix/module.nix { inherit self; };
      formatter.${system} = pkgs.nixfmt-tree;
    };
}
