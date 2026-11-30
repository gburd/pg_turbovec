{
  description = "pg_turbovec — PostgreSQL vector index backed by the TurboQuant quantizer";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
    }:
    let
      # nixpkgs 26.11 dropped x86_64-darwin; list the systems it still supports
      # rather than flake-utils' default set, so `nix flake check --all-systems`
      # evaluates.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
    in
    flake-utils.lib.eachSystem systems (
      system:
      let
        pkgs = import nixpkgs { inherit system; };
        lib = pkgs.lib;

        # nixpkgs' pinned cargo-pgrx set stops at 0.18.x; pg_turbovec
        # pins pgrx 0.19.4 (PG19 GA support; the 0.19 line), so we
        # build the matching cargo-pgrx here with the same `generic`
        # shape nixpkgs uses (pkgs/development/tools/rust/cargo-pgrx).
        cargo-pgrx_0_19 = pkgs.rustPlatform.buildRustPackage rec {
          pname = "cargo-pgrx";
          version = "0.19.4";
          src = pkgs.fetchCrate {
            inherit pname version;
            hash = "sha256-ePwf0BrzjZGlYda8OBIZ15QBTtbDEu7I69lF/llA1v4=";
          };
          cargoHash = "sha256-ZUxcx6AXzv5IahiKl3YfqPh9A9PL/QbL6qcGBdp/hNc=";
          nativeBuildInputs = [ pkgs.pkg-config ];
          # zstd: zstd-sys links the system libzstd via pkg-config on current
          # nixpkgs (the 2026-11-29 lock); nixpkgs' own cargo-pgrx lists it too.
          buildInputs = [
            pkgs.openssl
            pkgs.zstd
          ];
          # cargo-pgrx's test suite wants a pgrx-init'd home; skip.
          doCheck = false;
          meta.mainProgram = "cargo-pgrx";
        };

        # The turbovec kernel is pulled from a git rev (Cargo.lock
        # [[package]] source = "git+https://github.com/gburd/turbovec.git?rev=..."),
        # so cargo vendoring needs its output hash pinned. Nix keys these by
        # <crate>-<version> from Cargo.lock: when turbovec's version changes,
        # the key must change with it (a stale key fails vendoring with "A hash
        # was specified for turbovec-X, but there is no corresponding git
        # dependency"). nixpkgs' rustc links LLVM 21; turbovec's fork carry #5
        # makes that build (inline-asm vpdpbusd), so no toolchain override.
        cargoLock = {
          lockFile = ./Cargo.lock;
          outputHashes = {
            "turbovec-1.1.2" = "sha256-WsCuKZSnudUoskXl058bPr0S5SLKdAG6NaRC8jIyJMI=";
          };
        };

        # One buildPgrxExtension invocation per supported PG major.
        # `pg_test` stays off; the #[pg_test] suite needs a live
        # cluster and is CI's job, not the package build's.
        mkTurbovec =
          postgresql:
          pkgs.buildPgrxExtension {
            pname = "pg_turbovec";
            version = "2.16.4";
            src = self;
            inherit postgresql cargoLock;
            cargo-pgrx = cargo-pgrx_0_19;
            buildFeatures = [ "pg${lib.versions.major postgresql.version}" ];
            buildNoDefaultFeatures = true;
            # turbovec links BLAS for the k-means GEMM path.
            buildInputs = [ pkgs.openblas ];
            doCheck = false;
            meta = {
              description = "PostgreSQL vector index backed by the TurboQuant quantizer";
              homepage = "https://codeberg.org/gregburd/pg_turbovec";
              license = lib.licenses.asl20;
            };
          };
      in
      {
        # nixpkgs drops a PostgreSQL major once it reaches EOL and leaves a
        # throwing alias in its place (postgresql_13 in 2025-11, postgresql_14
        # in 2026-11), so build only the majors this nixpkgs still ships.
        # Cargo's pg13..pg19 features and CI (pgrx's own PostgreSQL download)
        # still cover every major; only the Nix packages follow nixpkgs.
        # buildPgrxExtension marks every pgrx extension broken on Darwin, so
        # the packages are Linux-only; the devShell stays on every system.
        packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux (
          let
            majors = [
              "13"
              "14"
              "15"
              "16"
              "17"
              "18"
              "19"
            ];
            shipped = builtins.filter (v: (builtins.tryEval pkgs."postgresql_${v}".version).success) majors;
          in
          lib.listToAttrs (
            map (v: lib.nameValuePair "pg_turbovec_${v}" (mkTurbovec pkgs."postgresql_${v}")) shipped
          )
          // {
            # `nix build` default: the current GA-latest PostgreSQL (19.0 GA
            # 2026-11-16).
            default = mkTurbovec pkgs.postgresql_19;
          }
        );

        devShells.default = pkgs.mkShell {
          buildInputs = with pkgs; [
            rustc
            cargo
            rustfmt
            clippy
            cargo-pgrx_0_19
            pkg-config
            openssl
            openblas
            libclang.lib
            postgresql_19
            # nixpkgs ships pg_config as its own output (not in bin/); put it on
            # PATH so `cargo pgrx init --pg19 "$(command -v pg_config)"` works.
            postgresql_19.pg_config
            bison
            flex
            readline
            zlib
            icu
          ];
          LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
        };
      }
    );
}
