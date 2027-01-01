{
  description = "fex - fast async 2-pane terminal file manager";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, rust-overlay, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };

        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [
            "rust-src"
            "rust-analyzer"
            "clippy"
            "rustfmt"
          ];
        };

        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };

        muslTarget = "${pkgs.stdenv.hostPlatform.parsed.cpu.name}-unknown-linux-musl";
        muslTargetUnderscore = pkgs.lib.replaceStrings [ "-" ] [ "_" ] muslTarget;
        muslTargetUpper = pkgs.lib.toUpper muslTargetUnderscore;
        muslCc = pkgs.pkgsStatic.stdenv.cc;

        rustToolchainStatic = rustToolchain.override {
          targets = [ muslTarget ];
        };

        rustPlatformStatic = pkgs.makeRustPlatform {
          cargo = rustToolchainStatic;
          rustc = rustToolchainStatic;
        };

        fexStatic = rustPlatformStatic.buildRustPackage (
          {
            pname = "fex-static";
            version = "0.2.0";
            src = self;

            cargoLock = {
              lockFile = ./Cargo.lock;
            };

            nativeBuildInputs = [
              pkgs.removeReferencesTo
            ];

            buildPhase = ''
              runHook preBuild
              cargo build --release --offline --target ${muslTarget}
              runHook postBuild
            '';

            installPhase = ''
              runHook preInstall
              install -Dm755 target/${muslTarget}/release/fex $out/bin/fex
              runHook postInstall
            '';

            postFixup = ''
              remove-references-to -t ${rustToolchainStatic} $out/bin/*
            '';

            allowedReferences = [ ];

            # Unit tests run in packages.default; skip here for static musl target.
            doCheck = false;

            meta = with pkgs.lib; {
              description = "Static musl build of fex for portable use across Linux distros";
              mainProgram = "fex";
              platforms = platforms.linux;
            };
          }
          // {
            "CC_${muslTargetUnderscore}" = "${muslCc}/bin/${muslCc.targetPrefix}cc";
            "AR_${muslTargetUnderscore}" = "${muslCc}/bin/${muslCc.targetPrefix}ar";
            "CARGO_TARGET_${muslTargetUpper}_LINKER" = "${muslCc}/bin/${muslCc.targetPrefix}cc";
            "CARGO_TARGET_${muslTargetUpper}_RUSTFLAGS" = "-C target-feature=+crt-static";
          }
        );
      in
      {
        packages = {
          default = rustPlatform.buildRustPackage {
            pname = "fex";
            version = "0.2.0";
            src = self;

            cargoLock = {
              lockFile = ./Cargo.lock;
            };

            nativeBuildInputs = [
              pkgs.makeWrapper
            ];

            nativeCheckInputs = [
              pkgs.ffmpeg
              pkgs.poppler-utils
            ];

            postInstall = ''
              wrapProgram $out/bin/fex \
                --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.ffmpeg pkgs.poppler-utils ]}
            '';

            meta = with pkgs.lib; {
              description = "Fast async 2-pane terminal file manager with media previews and Lua config";
              mainProgram = "fex";
              platforms = platforms.unix;
            };
          };
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          static = fexStatic;
        };

        devShells.default = pkgs.mkShell {
          packages = [
            rustToolchain
            pkgs.ffmpeg
            pkgs.poppler-utils
          ];

          RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";
        };
      }
    );
}
