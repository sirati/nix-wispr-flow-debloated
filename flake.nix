{
  description = "Wispr Flow for NixOS and macOS without Chromium running in the background";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs?ref=nixos-unstable";

    # Unofficial Linux port of the proprietary Wispr Flow dictation app (not
    # affiliated with Wispr). wispr-flow.nix reads it as a source tree; its
    # installer pin and patch scripts must match the rev, so bump the rev
    # deliberately and rebuild before switching.
    wispr-flow-linux = {
      url = "github:wispr-flow-linux/wispr-flow-linux/cd491a1d642c6156c8e6e84b4cb7d21449ffe28b";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    # Per-crate Nix Rust builds from Cargo's unit graph.
    unit2nix = {
      url = "github:brittonr/unit2nix/bf5ab90a9e596247e42c4ef32aefc94b80ff095e";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      wispr-flow-linux,
      unit2nix,
    }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
    in
    {
      nixosModules = {
        # programs.wisprFlow: the Linux port, with the headless shim.
        wispr-flow = {
          key = ./wispr-flow.nix;
          _file = ./wispr-flow.nix;
          imports = [ (import ./wispr-flow.nix { inherit wispr-flow-linux unit2nix; }) ];
        };
        # programs.wisprIme: dictation through fcitx5 instead of the clipboard.
        wispr-ime = {
          key = ./wispr-ime.nix;
          _file = ./wispr-ime.nix;
          imports = [ (import ./wispr-ime.nix { inherit unit2nix; }) ];
        };
        # services.dictationButtons: removed; tells to use headless.hotkeys.
        dictation-buttons = ./dictation-buttons.nix;
        default.imports = [
          self.nixosModules.wispr-flow
          self.nixosModules.wispr-ime
          self.nixosModules.dictation-buttons
        ];
      };

      # The Mac app (see darwin/wispr-flow.nix). Cross
      # compiling needs an Apple SDK toolchain, which the caller provides:
      #   lib.macWisprFlow { native; builders; darwin; daemon; user; localAsr ? null; }
      # with daemon = a cross build of ./wispr-headless/daemon, and
      # optionally signingIdentity, barColor, hotkeys, wisprPushToTalkKey,
      # wisprHandsFreeKey, rebindWisprShortcuts, suppressWisprShortcut,
      # doublePressMs, maxDictationSeconds and typing. With localAsr, also stdenv and sdk as for lib.macLlamaCpp
      # below, unless localAsr.llamaServer names another llama-server.
      lib.macWisprFlow = import ./darwin/wispr-flow.nix;

      # llama.cpp for Granite Speech (see llama-cpp/default.nix), cross-built
      # for the Mac with the same toolchain:
      #   lib.macLlamaCpp { native; stdenv; sdk; }
      # with stdenv = an stdenv whose cc is an aarch64-apple-darwin clang
      # and sdk = the macOS SDK it uses.
      lib.macLlamaCpp =
        {
          native,
          stdenv,
          sdk,
        }:
        native.callPackage ./llama-cpp { inherit stdenv sdk; };

      packages.${system} = {
        wispr-headless = pkgs.callPackage ./wispr-headless/daemon { inherit unit2nix; };
        wispr-ime = pkgs.callPackage ./wispr-ime { inherit unit2nix; };
        wispr-ime-helper = pkgs.callPackage ./wispr-ime/helper.nix { inherit wispr-flow-linux; };
        llama-cpp = pkgs.callPackage ./llama-cpp { };
      };

      checks.${system} =
        let
          electron = import ./electron.nix { inherit pkgs wispr-flow-linux; };
        in
        {
          inherit (self.packages.${system}) wispr-headless;
          wispr-ime = self.packages.${system}.wispr-ime.passthru.tests;
        }
        # The Electron 42 bridge's addons, smoke-tested under Electron 43.
        // nixpkgs.lib.optionalAttrs electron.bridge { wispr-sqlite-addons = electron.sqliteAddons; };
    };
}
