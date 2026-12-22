{
  description = "taskr, packaged for Nix (development itself stays on mise; see mise.toml)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # The Rust toolchain pinned in rust-toolchain.toml, which nixpkgs' rustc may not have yet.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { self, nixpkgs, rust-overlay }:
    let
      # The targets dist releases for (dist-workspace.toml).
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system: f (import nixpkgs { inherit system; overlays = [ rust-overlay.overlays.default ]; })
        );
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
        in
        rec {
          taskr = rustPlatform.buildRustPackage {
            pname = "taskr";
            inherit (cargoToml.workspace.package) version;

            # Only what cargo reads, so edits to docs or mise.toml don't rebuild the package.
            src = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./crates
                ./vendor
              ];
            };

            cargoLock = {
              lockFile = ./Cargo.lock;
              # One hash per git repository and rev in Cargo.lock. Bump these together with the
              # revs in Cargo.toml (nix build reports the new hash).
              outputHashes = {
                "dep2-core-0.1.0" = "sha256-u511VTPvh1rHFEKXwPpuPlVffMG2Tc65UQt1GT17Is8=";
                "subduction_veilid-0.1.0" = "sha256-dxjSWfoHE2qNIifV57uK1qf/EMCSyWimYmjhEWVLc68=";
              };
            };

            cargoBuildFlags = [ "-p" "taskr-cli" ];

            # clingo (vendor/clingo-sys, for `taskr plan`) is built with CMake + Ninja. Their setup
            # hooks are turned off (they would take over cargo's phases): build.rs drives CMake
            # itself through the `cmake` crate.
            nativeBuildInputs = [ pkgs.cmake pkgs.ninja pkgs.pkg-config ];
            # veilid-core (the Veilid transport) links the system SQLite.
            buildInputs = [ pkgs.sqlite ];
            dontUseCmakeConfigure = true;
            dontUseNinjaBuild = true;
            dontUseNinjaInstall = true;
            dontUseNinjaCheck = true;
            env.CMAKE_GENERATOR = "Ninja";

            # The test suite runs in CI and under mise (`cargo nextest`); here we only package.
            doCheck = false;

            meta = {
              description = "A Taskwarrior-inspired task and backlog CLI over Automerge documents";
              homepage = cargoToml.workspace.package.repository;
              license = with pkgs.lib.licenses; [ mit asl20 ];
              mainProgram = "taskr";
            };
          };
          default = taskr;
        }
      );
    };
}
