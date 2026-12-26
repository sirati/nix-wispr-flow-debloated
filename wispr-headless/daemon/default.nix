{
  lib,
  pkgs,
  stdenv,
  rustPlatform,
  unit2nix ? null,
  xvfb,
  setxkbmap,
  xkbcomp,
  dbus,
}:

let
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ./tests
    ];
  };
  meta = {
    description = "Recorder and speech indicator that stand in for Wispr Flow's hidden windows";
    license = lib.licenses.mit;
    mainProgram = "wispr-headless";
    platforms = lib.platforms.linux ++ [ "aarch64-darwin" ];
  };
  useUnit2nix =
    unit2nix != null
    && stdenv.hostPlatform == stdenv.buildPlatform
    && stdenv.hostPlatform.system == "x86_64-linux";
in
if useUnit2nix then
  let
    ws = unit2nix.lib.${stdenv.hostPlatform.system}.buildFromUnitGraph {
      inherit pkgs src;
      resolvedJson = ./build-plan.json;
    };
  in
  ws.workspaceMembers."wispr-headless".build.overrideAttrs (old: {
    inherit meta;
    passthru = (old.passthru or { }) // {
      unit2nix = ws;
    };
  })
else
  rustPlatform.buildRustPackage {
    pname = "wispr-headless";
    version = "0.1.0";

    inherit src meta;

    cargoLock.lockFile = ./Cargo.lock;
    cargoLock.outputHashes = {
      "dictation-api-0.1.0" = "sha256-zbzpO7WqjzXsa9MkrT4qW2LmpATuJuLyJB4wiTLSOmc=";
    };

    # Compile here; execute tests only in tests/kde-vm/run-queue.sh. Package
    # builds must not use the developer's live desktop as a test environment.
    # macOS packages are cross-built on Linux too.
    doCheck = false;
    nativeCheckInputs = lib.optionals stdenv.hostPlatform.isLinux [
      xvfb
      setxkbmap
      xkbcomp
      dbus
    ];
  }
