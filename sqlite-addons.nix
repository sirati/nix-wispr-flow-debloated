# Part of the Electron 42 bridge (electron.nix); delete with it.
#
# Wispr's two sqlite addons for Linux, built for `electron`:
# better-sqlite3-multiple-ciphers (its encrypted database) and sqlite3. The
# app carries Windows ones, and the port's prebuilt Linux ones are for
# Electron 42. Same recipe as the port's scripts/rebuild-native-modules.sh:
# its pinned lockfile and V8 patch, built against Electron's headers.
{
  lib,
  stdenv,
  fetchNpmDeps,
  npmHooks,
  nodejs,
  python3,
  removeReferencesTo,
  electron,
  wispr-flow-linux,
}:

stdenv.mkDerivation {
  pname = "wispr-sqlite-addons";
  inherit (electron) version;

  src = "${wispr-flow-linux}/scripts/native-modules";

  npmDeps = fetchNpmDeps {
    name = "wispr-sqlite-addons-npm-deps";
    src = "${wispr-flow-linux}/scripts/native-modules";
    hash = "sha256-dEE2VkYPD2j7SMo2uaCzb+fI10InHJgGqqWf0XqfyE0=";
  };

  nativeBuildInputs = [
    nodejs
    npmHooks.npmConfigHook
    python3
    removeReferencesTo
  ];

  # The packages' install scripts would fetch prebuilt addons, or build for
  # nodejs instead of Electron.
  npmRebuildFlags = [ "--ignore-scripts" ];

  # node_modules exists from npmConfigHook (after patchPhase) on. npm's own
  # node-gyp: the node-gyp package's wrapper sets npm_config_nodedir to nodejs,
  # and so does the hook, which takes precedence over --nodedir.
  buildPhase = ''
    runHook preBuild
    export npm_config_nodedir=${electron.headers}
    patch -d node_modules/better-sqlite3-multiple-ciphers -p1 \
      < ${wispr-flow-linux}/scripts/patches/v8-14.8-better-sqlite3-multiple-ciphers.patch
    for m in better-sqlite3-multiple-ciphers sqlite3; do
      (cd node_modules/$m && node ${nodejs}/lib/node_modules/npm/node_modules/node-gyp/bin/node-gyp.js \
        rebuild --release --jobs="$NIX_BUILD_CORES")
      grep -q '"nodedir": "${electron.headers}"' node_modules/$m/build/config.gypi \
        || { echo "$m was not configured for Electron's headers" >&2; exit 1; }
    done
    runHook postBuild
  '';

  # The port's smoke test (scripts/native-modules/smoke-test.sh), run as
  # Electron's own Node: both load, and an encrypted database is written,
  # read back with its key and refused with another.
  doCheck = true;
  checkPhase = ''
    runHook preCheck
    cat > smoke.js <<'EOF'
    const path = require("path");
    const Database = require("better-sqlite3-multiple-ciphers");
    require("sqlite3");
    const f = path.join(process.env.TMPDIR, "smoke.db");
    const open = (key) => {
      const db = new Database(f);
      db.pragma("cipher='sqlcipher'");
      db.pragma("key='" + key + "'");
      return db;
    };
    let db = open("correct horse battery staple");
    db.exec("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT)");
    db.prepare("INSERT INTO t(v) VALUES (?)").run("ok");
    db.close();
    db = open("correct horse battery staple");
    const row = db.prepare("SELECT v FROM t WHERE id=1").get();
    if (!row || row.v !== "ok") throw new Error("read-back failed");
    db.close();
    let rejected = false;
    try { open("wrong key").prepare("SELECT v FROM t").get(); } catch (e) { rejected = true; }
    if (!rejected) throw new Error("wrong key was accepted");
    console.log("sqlite addons: ABI " + process.versions.modules + ", encrypted round trip ok");
    EOF
    HOME=$TMPDIR ELECTRON_RUN_AS_NODE=1 ${lib.getExe electron} smoke.js
    runHook postCheck
  '';

  installPhase = ''
    runHook preInstall
    install -Dm755 node_modules/better-sqlite3-multiple-ciphers/build/Release/better_sqlite3.node \
      $out/better_sqlite3.node
    install -Dm755 node_modules/sqlite3/build/Release/node_sqlite3.node $out/node_sqlite3.node
    remove-references-to -t ${electron.headers} $out/*.node
    runHook postInstall
  '';

  meta = {
    description = "Wispr Flow's sqlite addons for Electron ${electron.version}";
    platforms = lib.platforms.linux;
  };
}
