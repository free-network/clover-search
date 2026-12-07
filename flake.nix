{
  description = "clover-search - full-text search engine for Freenet";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-utils.url = "github:numtide/flake-utils";
    freenet-shared = {
      url = "github:free-network/freenet-shared";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # `sentry-wasm-debug-files`, the UI deploy's post-build step (deploy.toml).
    sentry-relay = {
      url = "github:free-network/sentry-relay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay, flake-utils, freenet-shared, sentry-relay, ... }:
    {
      # services.clover-search: crawler service, build + publish timer, source search timer.
      nixosModules.default = import ./nix/module.nix self;
    } // flake-utils.lib.eachDefaultSystem (system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };
        freenet-shared-pkg = freenet-shared.packages.${system}.default;

        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" "clippy" "rustfmt" ];
          targets = [ "wasm32-unknown-unknown" ];
        };

        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };

        src = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = path: type:
            let rel = pkgs.lib.removePrefix (toString ./. + "/") (toString path);
            in !(pkgs.lib.hasPrefix "target" rel
              || pkgs.lib.hasPrefix "data" rel
              || pkgs.lib.hasPrefix ".claude" rel
              || rel == ".env");
        };

        # The crawler/builder/publisher CLI.
        clover-search = rustPlatform.buildRustPackage {
          pname = "clover-search";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
          inherit src;
          cargoLock = {
            lockFile = ./Cargo.lock;
            # Git crates (freenet-shared, atlas, delta) are fetched with builtins.fetchGit
            # instead of keeping a hash per crate.
            allowBuiltinFetchGit = true;
          };
          cargoBuildFlags = [ "-p" "clover-search" ];
          # Tests need the workspace's dev setup; run them in the dev shell.
          doCheck = false;
          nativeBuildInputs = [ pkgs.pkg-config ];
          # zstd-sys, lzma-sys and libsqlite3-sys link the system libraries when pkg-config finds them.
          # aws-lc-sys (rustls' provider, via swiftide/reqwest and sentry): nixpkgs sets
          # AWS_LC_SYS_USE_SYSTEM=1, so it links this.
          buildInputs = [ pkgs.zstd pkgs.xz pkgs.sqlite pkgs.aws-lc ];
          meta.mainProgram = "clover-search";
        };
      in
      {
        packages.default = clover-search;
        packages.clover-search = clover-search;

        # Evaluates the NixOS module in a throwaway system and builds its unit files, with a
        # stub package so the check doesn't compile the crawler.
        checks = pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          nixos-module =
            let
              stub = pkgs.writeShellScriptBin "clover-search" "exit 0";
              sys = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    boot.isContainer = true;
                    system.stateVersion = "25.11";
                    services.clover-search = {
                      enable = true;
                      package = stub;
                      signingKeyFile = "/etc/clover-search/publisher.key";
                      environmentFile = "/etc/clover-search/env";
                      sentryDsn = "https://k@o1.ingest.sentry.io/1";
                      admin = { enable = true; keyFile = "/etc/clover-search/reports.key"; };
                    };
                  }
                ];
              };
              names = [
                "clover-search-crawl.service"
                "clover-search-publish.service"
                "clover-search-build.timer"
                "clover-search-seed.service"
                "clover-search-sources.service"
                "clover-search-sources.timer"
                "clover-search-admin.service"
              ];
              copy = n: "cp ${sys.config.systemd.units.${n}.unit}/${n} $out/${n}\n";
            in
            pkgs.runCommand "clover-search-nixos-module" { } ''
              mkdir $out
              ${pkgs.lib.concatMapStrings copy names}
              grep -q 'ExecStart=.*crawl --seeds /nix/store/.*-seeds.toml' $out/clover-search-crawl.service
              grep -q 'LoadCredential=signing-key:/etc/clover-search/publisher.key' $out/clover-search-publish.service
              grep -q 'Conflicts=clover-search-crawl.service' $out/clover-search-sources.service
              grep -q 'EnvironmentFile=/etc/clover-search/env' $out/clover-search-crawl.service
              grep -q 'ExecStart=.*seed --grace 1d --refresh 10m' $out/clover-search-seed.service
              ! grep -q 'republish' $out/clover-search-publish.service
              grep -q 'SENTRY_DSN=https://k@o1.ingest.sentry.io/1' $out/clover-search-crawl.service
              grep -q 'ExecStart=.*admin --key %d/reports-key --listen 127.0.0.1:6565' $out/clover-search-admin.service
              grep -q 'LoadCredential=reports-key:/etc/clover-search/reports.key' $out/clover-search-admin.service
            '';
        };

        devShells.default = pkgs.mkShell {
          buildInputs = with pkgs; [
            # Rust toolchain
            rustToolchain
            cargo-watch
            cargo-edit

            # Dioxus CLI: keep in step with `dioxus` in crates/clover-ui/Cargo.toml
            dioxus-cli
            sentry-relay.packages.${system}.default

            # Build dependencies (zstd-sys/lzma-sys link these via pkg-config; sqlite is bundled)
            pkg-config
            zstd
            xz

            # For WASM. dx refuses to build unless wasm-bindgen-cli matches the
            # `wasm-bindgen` version in Cargo.lock exactly; bump both together.
            wasm-bindgen-cli_0_2_118
            binaryen # wasm-opt

            # Freenet shared tools (deploy-tool)
            freenet-shared-pkg
          ];

          RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";

          # sccache stalls builds on this setup; build without it.
          RUSTC_WRAPPER = "";

          shellHook = ''
            echo "clover-search environment"
            echo "  cargo test --workspace                 - run tests"
            echo "  clover-search crawl --once             - crawl via the local node (cargo run -p clover-search -- ...)"
            echo "  clover-search build && clover-search publish --key ~/.config/clover-search/publisher.key"
            echo "  deploy-tool deploy                     - publish the UI (needs CLOVER_PUBLISHER_VK, CLOVER_SHARD_CODE_HASH, CLOVER_CHUNK_CODE_HASH)"
            echo "Rust: $(rustc --version) | $(dx --version) | wasm-bindgen $(wasm-bindgen --version)"
          '';
        };
      }
    );
}
