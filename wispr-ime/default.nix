{
  lib,
  pkgs,
  stdenv,
  rustPlatform,
  unit2nix ? null,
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
    description = "Safe-Rust IBus front for GNOME that hands input to fcitx5 and lets dictation commit text";
    license = lib.licenses.mit;
    mainProgram = "wispr-ime";
    platforms = lib.platforms.linux;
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
  ws.workspaceMembers."wispr-ime".build.overrideAttrs (old: {
    inherit meta;
    passthru = (old.passthru or { }) // {
      unit2nix = ws;
      tests = ws.test.check."wispr-ime";
    };
  })
else
  rustPlatform.buildRustPackage {
    pname = "wispr-ime";
    version = "0.1.0";

    inherit src meta;

    cargoLock.lockFile = ./Cargo.lock;

    # The unit tests run here. The end-to-end test needs fcitx5 and dbus-daemon
    # and skips itself without them; the VM test (tests/ime-vm) covers it with
    # the real GNOME.
  }
