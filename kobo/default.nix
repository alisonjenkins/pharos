# The Kobo device package (KoboRoot.tgz): Cobalt at the pinned commit, with
# cobalt.patch applied and the Pharos app added as examples/pharos (ADR-0136).
# `nix build .#kobo`; Linux only.
{
  lib,
  stdenv,
  fetchFromGitHub,
  fetchurl,
  applyPatches,
  makeRustPlatform,
  rust-bin,
  writeShellScript,
  zig,
  pkg-config,
  perl,
  # The server the app signs in to when none was chosen on the reader. The
  # device build bakes it in. "" bakes in none (an empty PHAROS_KOBO_SERVER is
  # read as no server), so the Kobo asks for the address on first start. No
  # address lives in the repo: the default reads PHAROS_KOBO_SERVER from the
  # environment, which only an --impure build sees
  # (`PHAROS_KOBO_SERVER=https://… nix build --impure .#kobo`).
  server ? builtins.getEnv "PHAROS_KOBO_SERVER",
}:
let
  # Keep in step with cobalt.env.
  rev = "bfc6adcafc4b9020ceb18ae9d93326161b296305";
  cobalt = fetchFromGitHub {
    owner = "BandarLabs";
    repo = "Cobalt";
    inherit rev;
    hash = "sha256-RK3AKiQxTQ0xUGgUpCwO9Kn5uTdn6HSBae+sEl9KBg8=";
  };
  # The lock the build checks is the patched one (it gains kobo-pharos), so
  # vendor from the patched tree rather than Cobalt's own.
  patched = applyPatches {
    name = "cobalt-pharos-src";
    src = cobalt;
    patches = [ ./cobalt.patch ];
  };
  # `kobo package` builds Cobalt's PDF worker from MuPDF, which its
  # tools/pdf/build.sh downloads unless the archive is already there. Version
  # and hash are that script's; keep them in step when bumping Cobalt.
  mupdfArchive = "mupdf-1.28.7-source.tar.gz";
  mupdf = fetchurl {
    url = "https://github.com/ArtifexSoftware/mupdf-downloads/releases/download/1.28.7/${mupdfArchive}";
    sha256 = "4052527c5064dc15033f8c2d842665afd409be520c9f52945ef703e5dec9d3ea";
  };
  target = "armv7-unknown-linux-musleabihf";
  # Cobalt's rust-toolchain.toml.
  toolchain = rust-bin.stable."1.85.1".default.override { targets = [ target ]; };
  rustPlatform = makeRustPlatform {
    cargo = toolchain;
    rustc = toolchain;
  };
  # Cobalt's CI compiles the device's C (bundled SQLite, ring) with zig, which
  # carries musl headers; cc-rs's --target is dropped because zig spells the
  # triple arm-linux-musleabihf.
  armCc = writeShellScript "armv7-musl-cc" ''
    count=$#
    index=0
    while [ "$index" -lt "$count" ]; do
      argument="$1"
      shift
      case "$argument" in
        --target=*) ;;
        *) set -- "$@" "$argument" ;;
      esac
      index=$((index + 1))
    done
    # -fno-function-sections goes last to override cc-rs: with per-function
    # sections, zig 0.16 leaves some section symbols in sqlite3.o and ring's
    # curve25519.o undefined, and rust-lld fails linking kobod with
    # "undefined symbol: " (no name) from .ARM.exidx.
    exec ${zig}/bin/zig cc -target arm-linux-musleabihf -fno-sanitize=undefined "$@" -fno-function-sections
  '';
  armAr = writeShellScript "armv7-musl-ar" ''exec ${zig}/bin/zig ar "$@"'';
in
stdenv.mkDerivation {
  pname = "pharos-kobo";
  version = "0.1.0";
  src = patched;

  # kobo-pharos is a path package, so nothing new is downloaded for it.
  cargoDeps = rustPlatform.importCargoLock { lockFile = "${patched}/Cargo.lock"; };
  # nixpkgs' cargoSetupHook otherwise sets LIBSQLITE3_SYS_USE_PKG_CONFIG (and
  # friends), so the host test build links a system libsqlite3 that is not
  # here: Cobalt builds the bundled SQLite, as its own CI does.
  dontCargoUseSystemLibs = true;

  postPatch = ''
    mkdir -p examples/pharos
    cp -r ${./app}/. examples/pharos/
    chmod -R u+w examples/pharos
    mkdir -p target/pdf
    cp ${mupdf} target/pdf/${mupdfArchive}
  '';

  nativeBuildInputs = [
    toolchain
    rustPlatform.cargoSetupHook
    pkg-config
    perl # shasum, for tools/pdf/build.sh
  ];

  env = {
    PHAROS_KOBO_SERVER = server;
    "CC_${lib.replaceStrings [ "-" ] [ "_" ] target}" = "${armCc}";
    "AR_${lib.replaceStrings [ "-" ] [ "_" ] target}" = "${armAr}";
  };

  buildPhase = ''
    runHook preBuild
    export HOME="$TMPDIR"
    export ZIG_GLOBAL_CACHE_DIR="$TMPDIR/zig-cache"
    export ZIG_LOCAL_CACHE_DIR="$TMPDIR/zig-cache"
    cargo test --offline --locked -p kobo-pharos
    cargo build --offline --locked --release -p kobo-cli
    ./target/release/kobo package --out KoboRoot.tgz
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    install -Dm644 KoboRoot.tgz "$out/KoboRoot.tgz"
    runHook postInstall
  '';

  meta = {
    description = "Cobalt for Kobo e-readers with the Pharos app built in";
    license = lib.licenses.agpl3Only;
    platforms = lib.platforms.linux;
  };
}
