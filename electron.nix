# The Electron Wispr runs on: the one the port's recipe asks for by its
# argument name (electron_42 and so on).
#
# Bridge: nixpkgs refuses Electron 42 as end of life, and the port's recipe
# and its prebuilt sqlite addons are still for 42. While the recipe asks for
# electron_42, it gets Electron 43, with sqlite addons built for 43 here
# (sqlite-addons.nix). Once it asks for anything else, the bridge stops
# applying by itself and a warning says to delete it.
{ pkgs, wispr-flow-linux }:
let
  inherit (pkgs) lib;
  recipe = "${wispr-flow-linux}/nix/wispr-flow.nix";
  wanted = lib.filter (lib.hasPrefix "electron_") (
    lib.attrNames (builtins.functionArgs (import recipe))
  );
  name =
    if lib.length wanted == 1 then
      lib.head wanted
    else
      throw "wispr-flow: expected one electron_* argument in the port's recipe, got: ${toString wanted}";
  bridge = name == "electron_42";
  bridged = pkgs.electron_43-bin;
  # The recipe copies bin/electron as a shell script minus its exec line,
  # as nixpkgs' Electron 42 wrapper was. nixpkgs' wrappers are binaries now
  # (wrapGAppsHook3 brings makeBinaryWrapper), so it gets the same wrapper
  # as a shell script, with the sandbox helper the recipe points at its own.
  shellWrapped = pkgs.stdenvNoCC.mkDerivation {
    pname = "electron-shell-wrapper";
    inherit (bridged) version;
    dontUnpack = true;
    nativeBuildInputs = [
      pkgs.makeShellWrapper
      (pkgs.wrapGAppsHook3.override { makeWrapper = pkgs.makeShellWrapper; })
    ];
    buildInputs = [
      pkgs.gsettings-desktop-schemas
      pkgs.glib
      pkgs.gtk3
      pkgs.gtk4
    ];
    dontWrapGApps = true;
    installPhase = ''
      mkdir -p $out/bin
      ln -s ${bridged}/libexec $out/libexec
    '';
    preFixup = ''
      makeShellWrapper ${bridged}/libexec/electron/electron $out/bin/electron \
        "''${gappsWrapperArgs[@]}" \
        --set CHROME_DEVEL_SANDBOX $out/libexec/electron/chrome-sandbox
    '';
    passthru.unwrapped = bridged;
  };
in
{
  inherit recipe bridge;
  electron =
    if bridge then
      bridged
    else
      lib.warn ''
        wispr-flow: the port's recipe now asks for ${name}, so the Electron 42
        bridge is unused. Delete it: sqlite-addons.nix and the `bridge` paths
        of electron.nix, wispr-flow.nix and flake.nix.'' pkgs.${name};
  # For the recipe's callPackage.
  recipeArgs = lib.optionalAttrs bridge { electron_42 = shellWrapped; };
  sqliteAddons =
    if bridge then
      pkgs.callPackage ./sqlite-addons.nix {
        inherit wispr-flow-linux;
        electron = bridged;
      }
    else
      null;
}
