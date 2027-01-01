{
  description = "pharos — Rust media server (Jellyfin/Plex-compatible)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # crane: builds a cached `cargoArtifacts` (compiled deps) derivation reused
    # across commits, so the image build recompiles only changed workspace
    # crates instead of the whole dependency tree every time. Uses real cargo
    # (like buildRustPackage), so ffmpeg-the-third's modern `cargo::` build-cfgs
    # apply correctly — the reason crate2nix was ruled out.
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      nixpkgs,
      flake-utils,
      rust-overlay,
      crane,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };

        # ADR-0072: the `ffmpeg` binary the server spawns carries libplacebo,
        # which the GPU HDR tonemap route needs. ffmpeg 9.0.1's libplacebo
        # filter fails to configure with a Vulkan hw device on radv
        # ("Error initializing filters", EINVAL, no log line), where 8.x runs
        # the same graph, so the binary is the 8.x line while the libav libs
        # ffmpeg-the-third links stay on pkgs.ffmpeg-headless. Fixtures keep
        # plain ffmpeg-headless (a cached input).
        ffmpegGpu = pkgs.ffmpeg_8-headless.override { withPlacebo = true; };

        # Pinned toolchain (rust + clippy + rustfmt + wasm target).
        # Used by the devShell + the buildRustPackage builds below so
        # the server/worker binaries compile with the same compiler that
        # `cargo nextest` does.
        rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

        # `dx build` requires wasm-bindgen-cli to EXACTLY match the
        # wasm-bindgen crate the project locks (0.2.132 in Cargo.lock),
        # and nixpkgs' default moves on its own schedule, so build the matching
        # version from crates.io. (Bump version + both hashes together when
        # dioxus bumps its wasm-bindgen pin.)
        wasmBindgenCli = pkgs.rustPlatform.buildRustPackage rec {
          pname = "wasm-bindgen-cli";
          version = "0.2.132";
          src = pkgs.fetchCrate {
            inherit pname version;
            hash = "sha256-0pbTFWToqP5jwtI3gB4b22w3nOTHJX79sV8hlV+4Vr4=";
          };
          cargoHash = "sha256-yvbjaXTk8Mk0ETP4NJAzbS8hJffCgxFDoMsVeE25YH0=";
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.openssl ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.curl ];
          # nixpkgs' cargoSetupHook otherwise sets AWS_LC_SYS_USE_SYSTEM, and
          # there is no system AWS-LC here: aws-lc-sys builds its vendored one.
          dontCargoUseSystemLibs = true;
          doCheck = false;
        };


        # `dx` must match the Dioxus version the workspace locks
        # (0.8.0-alpha.4; the move to 0.8 is ADR-0078); nixpkgs ships 0.7. Built with the pinned
        # toolchain: dioxus-cli 0.8 needs rustc 1.93. Bump version and both
        # hashes together with the `dioxus` workspace dep.
        dioxusCli = (pkgs.makeRustPlatform { cargo = rustToolchain; rustc = rustToolchain; }).buildRustPackage rec {
          pname = "dioxus-cli";
          version = "0.8.0-alpha.4";
          src = pkgs.fetchCrate {
            inherit pname version;
            hash = "sha256-r+FaJZZlgozckCJoCd5C5Vt95cKIYqTRXq2RGLFkTMw=";
          };
          cargoHash = "sha256-HDTXHWIjm/VmCLU+l9l+Q0TkjjT57ae1KoPUm+4LAgY=";
          buildFeatures = [ "no-downloads" "disable-telemetry" ];
          env.OPENSSL_NO_VENDOR = 1;
          # nixpkgs' cargoSetupHook otherwise sets AWS_LC_SYS_USE_SYSTEM, and
          # there is no system AWS-LC here: aws-lc-sys builds its vendored one.
          dontCargoUseSystemLibs = true;
          nativeBuildInputs = [ pkgs.pkg-config pkgs.cacert pkgs.makeWrapper ];
          buildInputs = [ pkgs.openssl ];
          doCheck = false;
          meta.mainProgram = "dx";
        };

        # Source for the cargo-based binary build (exclude build outputs).
        repoSrc = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = path: _type:
            let rel = pkgs.lib.removePrefix (toString ./. + "/") (toString path);
            in !(pkgs.lib.hasPrefix "target" rel
                  || pkgs.lib.hasPrefix "result" rel
                  || pkgs.lib.hasPrefix ".git" rel);
        };

        # The server + the out-of-process transcode worker (crash-isolated
        # HLS/segment encoder + libav tiny-op pool), built together with the
        # default ffmpeg backend (now libav/ffmpeg-lib — the hybrid).
        #
        # Built via cargo (buildRustPackage) rather than crate2nix: the libav
        # FFI crate (ffmpeg-the-third) emits its API-version cfgs through a
        # build script in the modern `cargo::` form + a large cfg set that the
        # pinned nixpkgs `buildRustCrate` mis-handles, so crate2nix compiled
        # the pre-5.1 libswresample API and failed against ffmpeg 8.1. Real
        # cargo applies the build-script cfgs correctly. pkg-config + the
        # ffmpeg dev libs + bindgenHook mirror the devShell's backend-lib env.
        craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
        # Base args shared by the deps cache, the binary build, AND the test
        # check — one compiled-deps artifact serves all three.
        pharosCommonArgs = {
          pname = "pharos";
          version = "0.0.0";
          src = repoSrc;
          strictDeps = true;
          # ffmpeg-the-third's *-sys crate runs bindgen over the libav headers;
          # bindgenHook supplies libclang + include paths, pkg-config + the
          # ffmpeg dev libs resolve/link the same ffmpeg the runtime uses. Real
          # cargo (crane) applies the crate's modern `cargo::` build-cfgs
          # correctly — the correctness reason crate2nix was ruled out.
          # capnp: pharos-api's build.rs runs capnpc, which shells out to the
          # Cap'n Proto compiler (017).
          # mold: .cargo/config.toml links the native target with
          # `-fuse-ld=mold` (ADR 0174), so every cargo build here needs ld.mold.
          nativeBuildInputs = [ pkgs.pkg-config pkgs.rustPlatform.bindgenHook pkgs.capnproto pkgs.mold ];
          # openblas: pharos-align's CPU forward pass calls cblas_sgemm (spec 039).
          buildInputs = [ pkgs.ffmpeg-headless.dev pkgs.openblas ];
        };
        # Compile the dependency tree ONCE — a store artifact cached across
        # commits (keyed by Cargo.lock + build inputs). A code-only change then
        # recompiles just the workspace crates, not all of crates.io.
        pharosDeps = craneLib.buildDepsOnly pharosCommonArgs;
        # Checks (tests/doctests/clippy) build with the `ci` cargo profile
        # (Cargo.toml: dev with optimised deps) on their own deps artifact:
        # crane defaults to `release`, and optimising ~160 test binaries
        # dominated CI wall-clock. The shipped binary stays `release`.
        ciArgs = pharosCommonArgs // { CARGO_PROFILE = "ci"; };
        pharosCiDeps = craneLib.buildDepsOnly ciArgs;
        pharosBins = craneLib.buildPackage (
          pharosCommonArgs
          // {
            cargoArtifacts = pharosDeps;
            # Only the two server-side binaries; the wasm UI crate is built
            # separately by `dx` (pharosUiBundle). `pharos-server/postgres`
            # compiles the runtime-selectable Postgres backend + the distributed
            # SyncPlay coordinator + the `admin db-migrate` command into the
            # shipped image, so a `postgres://` config.database.url (and the
            # zero-downtime multi-replica path) works — the default ffmpeg-lib
            # feature is preserved (additive).
            cargoExtraArgs =
              "--package pharos-server --package pharos-transcode --features pharos-server/postgres";
            # The suite runs in `pharosTests` (below); don't re-run it here.
            doCheck = false;
          }
        );
        # Test the ACTUAL shipped artifact: run the whole workspace suite via
        # nextest INSIDE the nix sandbox, on the same compiled deps. `--profile
        # nix` gives heavy seed tests generous timeouts (the sandbox's store
        # disk is slower than a warm devShell). `.#pharos-tests` is wired as a
        # flake `check`, so `nix flake check` (CI) gates the binary on a green
        # suite built from the exact same source + toolchain that ships.
        pharosTests = craneLib.cargoNextest (
          ciArgs
          // {
            cargoArtifacts = pharosCiDeps;
            cargoExtraArgs = "--workspace";
            cargoNextestExtraArgs = "--profile nix";
            # HEAVY ffmpeg integration tests (whole-file VP9 encodes etc.) are
            # `#[ignore]`d and skipped by a default nextest run; the in-process
            # libav paths + the ephemeral-port client-compat server run fine in
            # the sandbox (loopback is up). ffmpeg-headless IS on PATH for the
            # cheap BEHAVIORAL guards (e.g. mpegts_segment_timeline, ~1 s of
            # lavfi synth): V30's lesson is that argv-string assertions pass
            # even when the muxer ignores the flag, so those guards must run
            # real ffmpeg in CI, not only in a devShell.
            # dvdauthor's spumux builds the real dvd_subtitle source the
            # image-subtitle extraction test decodes (spec 019).
            # node runs the TV bridge's Back handling on a stub page (B1508).
            nativeBuildInputs = pharosCommonArgs.nativeBuildInputs ++ [
              pkgs.ffmpeg-headless
              pkgs.dvdauthor
              pkgs.nodejs_22
            ];
          }
        );
        # nextest doesn't run doctests — cover them separately (same deps).
        pharosDoctests = craneLib.cargoDocTest (
          ciArgs
          // {
            cargoArtifacts = pharosCiDeps;
            cargoExtraArgs = "--workspace";
          }
        );
        # Lint + format gates on the same compiled deps — V17's
        # `-D warnings` (clippy::unwrap_used/expect_used deny) enforced here.
        pharosClippy = craneLib.cargoClippy (
          ciArgs
          // {
            cargoArtifacts = pharosCiDeps;
            cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
          }
        );
        # `pharosClippy` builds with default features, so the `postgres`
        # backend's server code (AnyStore, which `Stores` aliases) is never
        # type-checked there and rotted once already (person_image_backfill's
        # tests). Compile-only on purpose: the store's real-Postgres tests run
        # in `pharosPgTests`; this only has to keep pharos-server's lib, bins
        # and tests building under the feature. Same deps artifact as the
        # other checks; the postgres-only crates are checked, not built, here.
        pharosClippyPostgres = craneLib.cargoClippy (
          ciArgs
          // {
            pname = "pharos-clippy-postgres";
            cargoArtifacts = pharosCiDeps;
            cargoClippyExtraArgs = "-p pharos-server --features pharos-server/postgres --all-targets -- -D warnings";
          }
        );
        # Spec 042 slice 2 / ADR-0125: whisper.cpp under `whisper-rs`, behind
        # pharos-align's `recognise` feature. Its build runs cmake and compiles
        # the Vulkan shaders with glslc, then links the Vulkan loader.
        recogniseTools = [ pkgs.cmake pkgs.shaderc ];
        # Host libraries: cmake's find_package searches buildInputs only.
        recogniseLibs = [ pkgs.vulkan-headers pkgs.vulkan-loader ];
        # The workspace checks never enable `recognise`, so lint it here.
        # Own deps artifact: the C++ build stays out of every other check.
        alignerRecogniseArgs = ciArgs // {
          pname = "pharos-align-recognise";
          cargoExtraArgs = "--package pharos-align --features recognise";
          nativeBuildInputs = pharosCommonArgs.nativeBuildInputs ++ recogniseTools;
          buildInputs = pharosCommonArgs.buildInputs ++ recogniseLibs;
          # cmake's setup hook would take over the build phase.
          dontUseCmakeConfigure = true;
        };
        alignerRecogniseClippy = craneLib.cargoClippy (
          alignerRecogniseArgs
          // {
            cargoArtifacts = craneLib.buildDepsOnly alignerRecogniseArgs;
            cargoClippyExtraArgs = "--package pharos-align --features recognise --all-targets -- -D warnings";
          }
        );
        # The separator (spec 042 slice 3) includes the network the flake
        # converts, so its build needs PHAROS_SEPARATOR_MODEL.
        alignerSeparateArgs = ciArgs // {
          pname = "pharos-align-separate";
          cargoExtraArgs = "--package pharos-align --features separate";
          PHAROS_SEPARATOR_MODEL = separatorModel;
        };
        alignerSeparateClippy = craneLib.cargoClippy (
          alignerSeparateArgs
          // {
            cargoArtifacts = craneLib.buildDepsOnly alignerSeparateArgs;
            cargoClippyExtraArgs = "--package pharos-align --features separate --all-targets -- -D warnings";
          }
        );
        pharosFmt = craneLib.cargoFmt { inherit (pharosCommonArgs) pname version src; };
        # Postgres-backend conformance: the store trait suite run against a REAL
        # Postgres started INSIDE the nix sandbox (TCP on loopback — the sandbox
        # allows 127.0.0.1, no external service). So `nix flake check` exercises
        # the actual postgres backend hermetically, not just compiles it. The
        # `backend_conformance` test's postgres arm keys off
        # PHAROS_TEST_POSTGRES_URL (set below); its sqlite arm runs in the plain
        # `checks.tests` already.
        pharosPgTests = craneLib.cargoNextest (
          ciArgs
          // {
            cargoArtifacts = pharosCiDeps;
            cargoExtraArgs = "-p pharos-store-sqlx --features postgres";
            cargoNextestExtraArgs = "--profile nix";
            nativeBuildInputs = pharosCommonArgs.nativeBuildInputs ++ [ pkgs.postgresql ];
            preCheck = ''
              export PGDATA="$TMPDIR/pgdata"
              initdb -U postgres --auth=trust --locale=C --encoding=UTF8 \
                -D "$PGDATA" >/dev/null 2>&1
              # Throwaway DB: durability is worthless here, and fsync dominated
              # every per-test CREATE DATABASE. NEVER use these in production.
              pg_ctl -D "$PGDATA" \
                -o "-h 127.0.0.1 -p 5433 -k $TMPDIR -c fsync=off -c synchronous_commit=off -c full_page_writes=off" \
                -w start
              createdb -h 127.0.0.1 -p 5433 -U postgres pharos_test
              export PHAROS_TEST_POSTGRES_URL="postgres://postgres@127.0.0.1:5433/pharos_test"
            '';
            postCheck = ''
              pg_ctl -D "$PGDATA" stop >/dev/null 2>&1 || true
            '';
          }
        );
        # The two server binaries in the `ci` profile, for the Playwright jobs.
        # `ci` inherits `dev`, so `debug_assertions` stays on and the test-only
        # `admin seed-playwright-user` command is compiled in (release strips
        # it). Reusing `pharosCiDeps`, which `nix flake check` already builds,
        # means a CI run compiles only the workspace crates, once per commit,
        # in the shared store instead of a cold `cargo build` per job.
        pharosTestBins = craneLib.buildPackage (
          ciArgs
          // {
            pname = "pharos-test-bins";
            cargoArtifacts = pharosCiDeps;
            cargoExtraArgs = "--package pharos-server --package pharos-transcode";
            doCheck = false;
          }
        );
        pharos = pharosBins;
        # Bundled into the OCI image + pointed at via PHAROS_TRANSCODE_WORKER
        # (the two binaries share one store path here, but the env var is the
        # explicit first-choice lookup in worker/proc.rs regardless).
        transcodeWorker = pharosBins;

        # ─── Creative-Commons test media ──────────────────────────
        # Pinned URLs + sha256 so the corpus is bit-identical across
        # hosts. Licenses recorded inline so the audit trail lives
        # next to the fetcher.
        bbb360 = pkgs.fetchurl {
          url = "https://test-videos.co.uk/vids/bigbuckbunny/webm/vp9/360/Big_Buck_Bunny_360_10s_1MB.webm";
          hash = "sha256:0n4wjcy95idw59biq105j1k6hcirkj86s7cybpzzshd0kzfzwakb";
          # Big Buck Bunny © Blender Foundation, CC-BY 3.0
          # https://peach.blender.org/about/
          meta.license = pkgs.lib.licenses.cc-by-30;
        };
        bbb720 = pkgs.fetchurl {
          url = "https://test-videos.co.uk/vids/bigbuckbunny/webm/vp9/720/Big_Buck_Bunny_720_10s_2MB.webm";
          hash = "sha256:0dbjndi62f570hl1m29sirxsikaa5q93g08wmb77fcnraa6kfng0";
          meta.license = pkgs.lib.licenses.cc-by-30;
        };
        bbb1080 = pkgs.fetchurl {
          url = "https://test-videos.co.uk/vids/bigbuckbunny/webm/vp9/1080/Big_Buck_Bunny_1080_10s_5MB.webm";
          hash = "sha256:0ljxfk30n57zhq9z3mb8ww7vj2bb7qkshjqr6w7nqbblvkbs649h";
          meta.license = pkgs.lib.licenses.cc-by-30;
        };
        wikimediaExampleOgg = pkgs.fetchurl {
          url = "https://upload.wikimedia.org/wikipedia/commons/c/c8/Example.ogg";
          hash = "sha256:0ahq339irazfnlrdjhxczlf803b1jd9b8kr2077lgj74mbc5cyzm";
          # Public domain (Wikimedia Commons).
          meta.license = pkgs.lib.licenses.publicDomain;
        };
        kevinMacLeodCarefree = pkgs.fetchurl {
          url = "https://incompetech.com/music/royalty-free/mp3-royaltyfree/Carefree.mp3";
          hash = "sha256:04g36gblzryj9jalkld4k7lfq1vrcwn4916l9xcv3n9hlrqbfcw4";
          # Kevin MacLeod "Carefree", CC-BY 4.0.
          # https://incompetech.com/wordpress/2013/06/carefree/
          meta.license = pkgs.lib.licenses.cc-by-40;
        };

        # ─── Test media corpus ────────────────────────────────────
        #
        # Split per fixture so a change to ONE doesn't invalidate the
        # whole tree. Each sub-derivation lands in /nix/store keyed by
        # its own inputs; finer granularity = more cache reuse across
        # nixpkgs bumps (a ffmpeg-headless rev change only invalidates
        # the encodes that actually depend on it, not the cp-only
        # fixtures).
        #
        # Upstream test-videos.co.uk BBB samples are video-only. We mux
        # a silent Opus track in at build time so the corpus exercises
        # the full audio+video pipeline through jellyfin-web's
        # htmlVideoPlayer. The Opus track is generated via ffmpeg's
        # `anullsrc` lavfi source; output is bit-identical across
        # builds because nix sets SOURCE_DATE_EPOCH.

        # Per-resolution silent-Opus mux for the BBB fixtures. `-c:v
        # copy` keeps it fast — only the new audio track is encoded.
        addSilence = name: src:
          pkgs.runCommand name
            { nativeBuildInputs = [ pkgs.ffmpeg-headless ]; } ''
            dur=$(ffprobe -v error -show_entries format=duration \
                          -of default=nw=1:nk=1 ${src})
            ffmpeg -hide_banner -loglevel error -nostdin \
                   -i ${src} \
                   -f lavfi -t "$dur" -i "anullsrc=channel_layout=stereo:sample_rate=48000" \
                   -c:v copy -c:a libopus -b:a 64k \
                   -map 0:v:0 -map 1:a:0 \
                   -shortest $out
          '';
        bbb360Webm = addSilence "bbb-360p.webm" bbb360;
        bbb720Webm = addSilence "bbb-720p.webm" bbb720;
        bbb1080Webm = addSilence "bbb-1080p.webm" bbb1080;

        # Synthetic AV-confirm fixture: 10 s of ffmpeg `testsrc`
        # muxed with a 440 Hz sine tone. Confirms jellyfin-web's audio
        # path end-to-end (BBB clips above are silent).
        avConfirmWebm =
          pkgs.runCommand "test-av-confirm.webm"
            { nativeBuildInputs = [ pkgs.ffmpeg-headless ]; } ''
            ffmpeg -hide_banner -loglevel error -nostdin \
                   -f lavfi -i "testsrc=duration=10:size=640x480:rate=30" \
                   -f lavfi -i "sine=frequency=440:duration=10:sample_rate=48000" \
                   -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -row-mt 1 \
                   -pix_fmt yuv420p \
                   -c:a libopus -b:a 64k \
                   -shortest \
                   $out
          '';

        # Subtitle-confirm fixture: testsrc + tone + embedded WebVTT.
        # Sidecar .vtt is built separately so a tweak to the cue text
        # doesn't reshell the slow VP9 encode.
        subtitlesVtt = pkgs.writeText "test-subtitles.vtt" ''
          WEBVTT

          00:00:00.500 --> 00:00:03.000
          Pharos subtitle smoke test

          00:00:03.500 --> 00:00:06.000
          If you see this, external VTT works

          00:00:06.500 --> 00:00:09.500
          End of test
        '';
        subtitlesWebm =
          pkgs.runCommand "test-subtitles.webm"
            { nativeBuildInputs = [ pkgs.ffmpeg-headless ]; } ''
            ffmpeg -hide_banner -loglevel error -nostdin \
                   -f lavfi -i "testsrc=duration=10:size=640x480:rate=30" \
                   -f lavfi -i "sine=frequency=523.25:duration=10:sample_rate=48000" \
                   -i ${subtitlesVtt} \
                   -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -row-mt 1 \
                   -pix_fmt yuv420p \
                   -c:a libopus -b:a 64k \
                   -c:s webvtt \
                   -map 0:v:0 -map 1:a:0 -map 2:s:0 \
                   -metadata:s:s:0 language=eng \
                   -metadata:s:s:0 title="English" \
                   -shortest \
                   $out
          '';

        # Track-switch fixture: testsrc + two audio tracks (440 Hz eng,
        # 880 Hz jpn). Picking the second track renegotiates playback.
        dualAudioWebm =
          pkgs.runCommand "test-dual-audio.webm"
            { nativeBuildInputs = [ pkgs.ffmpeg-headless ]; } ''
            ffmpeg -hide_banner -loglevel error -nostdin \
                   -f lavfi -i "testsrc=duration=10:size=640x480:rate=30" \
                   -f lavfi -i "sine=frequency=440:duration=10:sample_rate=48000" \
                   -f lavfi -i "sine=frequency=880:duration=10:sample_rate=48000" \
                   -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -row-mt 1 \
                   -pix_fmt yuv420p \
                   -c:a libopus -b:a 64k \
                   -map 0:v:0 -map 1:a:0 -map 2:a:0 \
                   -metadata:s:a:0 language=eng \
                   -metadata:s:a:1 language=jpn \
                   -shortest \
                   $out
          '';

        # Image-subtitle fixture: an NTSC 16:9 DVD-style MPEG-2 programme
        # with a real `dvd_subtitle` track, made by dvdauthor's spumux from
        # two solid PNG cues (ffmpeg cannot encode a bitmap subtitle from
        # text), re-encoded to VP9/Opus in Matroska
        # with the subtitle copied.
        dvdSubtitleMkv =
          pkgs.runCommand "test-dvd-subtitle.mkv"
            {
              nativeBuildInputs = [
                pkgs.ffmpeg-headless
                pkgs.dvdauthor
              ];
            } ''
            ffmpeg -hide_banner -loglevel error -nostdin \
                   -f lavfi -i "color=c=white:s=240x48,format=rgba" \
                   -frames:v 1 cue1.png
            ffmpeg -hide_banner -loglevel error -nostdin \
                   -f lavfi -i "color=c=yellow:s=160x48,format=rgba" \
                   -frames:v 1 cue2.png
            ffmpeg -hide_banner -loglevel error -nostdin \
                   -f lavfi -i "testsrc=duration=10:size=720x480:rate=30000/1001" \
                   -f lavfi -i "sine=frequency=440:duration=10:sample_rate=48000" \
                   -target ntsc-dvd -aspect 16:9 -shortest base.mpg
            cat > subs.xml <<XML
            <subpictures><stream>
            <spu start="00:00:00.50" end="00:00:02.50" image="cue1.png" xoffset="240" yoffset="400"/>
            <spu start="00:00:04.00" end="00:00:06.00" image="cue2.png" xoffset="280" yoffset="400"/>
            </stream></subpictures>
            XML
            spumux -m dvd subs.xml < base.mpg > subbed.mpg
            ffmpeg -hide_banner -loglevel error -nostdin -i subbed.mpg \
                   -map 0:v -map 0:a -map 0:s \
                   -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -row-mt 1 \
                   -pix_fmt yuv420p -aspect 16:9 \
                   -c:a libopus -b:a 64k -c:s copy \
                   -metadata:s:s:0 language=eng \
                   $out
          '';

        # Assembly-only derivation. Pure cp + cat — no ffmpeg here.
        # Each cp is from an already-cached store path; the assembly
        # itself is cheap and re-runs trivially when any one sub-fixture
        # changes (without re-encoding the others).
        pharosTestMedia = pkgs.runCommand "pharos-test-media" { } ''
          mkdir -p $out
          cp ${bbb360Webm}  $out/01-big-buck-bunny-360p.webm
          cp ${bbb720Webm}  $out/02-big-buck-bunny-720p.webm
          cp ${bbb1080Webm} $out/03-big-buck-bunny-1080p.webm
          cp ${wikimediaExampleOgg}  $out/04-wikimedia-example.ogg
          cp ${kevinMacLeodCarefree} $out/05-carefree.mp3
          cp ${avConfirmWebm} $out/06-test-av-confirm.webm
          cp ${subtitlesVtt}  $out/07-test-subtitles.vtt
          cp ${subtitlesWebm} $out/07-test-subtitles.webm
          cp ${dualAudioWebm} $out/08-test-dual-audio.webm
          cp ${dvdSubtitleMkv} $out/09-test-dvd-subtitle.mkv
          cat > $out/LICENSES.txt <<EOF
        01-big-buck-bunny-360p.webm   CC-BY 3.0       https://peach.blender.org/about/  (silent Opus track muxed at build)
        02-big-buck-bunny-720p.webm   CC-BY 3.0       https://peach.blender.org/about/  (silent Opus track muxed at build)
        03-big-buck-bunny-1080p.webm  CC-BY 3.0       https://peach.blender.org/about/  (silent Opus track muxed at build)
        04-wikimedia-example.ogg      Public Domain   https://commons.wikimedia.org/wiki/File:Example.ogg
        05-carefree.mp3               CC-BY 4.0       https://incompetech.com/wordpress/2013/06/carefree/
        06-test-av-confirm.webm       Synthetic       ffmpeg lavfi testsrc + 440 Hz sine, generated at build time
        07-test-subtitles.webm        Synthetic       testsrc + 523 Hz tone + embedded WebVTT track (English)
        07-test-subtitles.vtt         Synthetic       sidecar VTT for 07-test-subtitles.webm
        08-test-dual-audio.webm       Synthetic       testsrc + 440 Hz (eng) and 880 Hz (jpn) audio tracks
        09-test-dvd-subtitle.mkv      Synthetic       720x480 16:9 VP9 + Opus + dvd_subtitle (spumux), two cues
        EOF
        '';

        # Sibling OCI image whose only job is to copy
        # `pharosTestMedia` into the pharos_media docker volume on
        # demand. dev-stack runs it as a one-shot during bring-up.
        testMediaImage = pkgs.dockerTools.buildLayeredImage {
          name = "pharos-test-media";
          tag = "latest";
          architecture = if pkgs.stdenv.hostPlatform.isAarch64 then "arm64" else "amd64";
          contents = [
            pkgs.busybox
            pharosTestMedia
          ];
          config = {
            Entrypoint = [
              "/bin/sh"
              "-c"
              "cp -rL ${pharosTestMedia}/. /media/ && chmod -R a+r /media && echo '>>> test media populated:' && ls /media"
            ];
          };
        };

        # Per-test fixture corpus for `tests/ffmpeg_integration.rs`.
        # Built once, cached in /nix/store, consumed via the
        # `PHAROS_TEST_FIXTURES` env var the devShell exports. Keeps
        # the slow VP9 encodes out of `cargo nextest`.
        pharosIntegrationFixtures =
          pkgs.runCommand "pharos-integration-fixtures"
            { nativeBuildInputs = [ pkgs.ffmpeg-headless ]; } ''
              mkdir -p $out
              # 1. Base VP9 + Opus (3s, 320x240) — make_video_fixture.
              ffmpeg -hide_banner -loglevel error -nostdin \
                     -f lavfi -i "testsrc=duration=3:size=320x240:rate=10" \
                     -f lavfi -i "sine=frequency=440:duration=3" \
                     -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -row-mt 1 \
                     -b:v 200k \
                     -c:a libopus \
                     -shortest \
                     $out/video.webm

              # 2. Opus-only (2s) — make_audio_fixture.
              ffmpeg -hide_banner -loglevel error -nostdin \
                     -f lavfi -i "sine=frequency=440:duration=2" \
                     -c:a libopus \
                     $out/audio.webm

              # 3. VP9 + Opus + embedded WebVTT — make_subtitled_video_fixture.
              cat > $out/subs.vtt <<VTT
              WEBVTT

              00:00:00.500 --> 00:00:02.000
              Hello pharos
              VTT
              ffmpeg -hide_banner -loglevel error -nostdin \
                     -f lavfi -i "testsrc=duration=3:size=320x240:rate=10" \
                     -f lavfi -i "sine=frequency=440:duration=3" \
                     -i $out/subs.vtt \
                     -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -row-mt 1 \
                     -b:v 200k \
                     -c:a libopus \
                     -c:s webvtt \
                     -map 0:v:0 -map 1:a:0 -map 2:s:0 \
                     -metadata:s:s:0 language=eng \
                     -shortest \
                     $out/subbed.webm

              # 4. VP9 + two distinct audio tracks (440 Hz vs 880 Hz)
              # — drives W1 audio-track-switching integration tests.
              # Track 0 (eng) = 440 Hz tone, track 1 (jpn) = 880 Hz tone.
              ffmpeg -hide_banner -loglevel error -nostdin \
                     -f lavfi -i "testsrc=duration=3:size=320x240:rate=10" \
                     -f lavfi -i "sine=frequency=440:duration=3" \
                     -f lavfi -i "sine=frequency=880:duration=3" \
                     -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -row-mt 1 \
                     -b:v 200k \
                     -c:a libopus \
                     -map 0:v:0 -map 1:a:0 -map 2:a:0 \
                     -metadata:s:a:0 language=eng \
                     -metadata:s:a:1 language=jpn \
                     -shortest \
                     $out/dualaudio.mkv

              # 5. VP9 + opus + two embedded subtitle tracks (eng + jpn)
              # — drives W2 burn-in integration tests.
              cat > $out/subs_eng.vtt <<VTT
              WEBVTT

              00:00:00.500 --> 00:00:02.000
              English subtitle
              VTT
              cat > $out/subs_jpn.vtt <<VTT
              WEBVTT

              00:00:00.500 --> 00:00:02.000
              日本語字幕
              VTT
              ffmpeg -hide_banner -loglevel error -nostdin \
                     -f lavfi -i "testsrc=duration=3:size=320x240:rate=10" \
                     -f lavfi -i "sine=frequency=440:duration=3" \
                     -i $out/subs_eng.vtt \
                     -i $out/subs_jpn.vtt \
                     -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -row-mt 1 \
                     -b:v 200k \
                     -c:a libopus \
                     -c:s webvtt \
                     -map 0:v:0 -map 1:a:0 -map 2:s:0 -map 3:s:0 \
                     -metadata:s:s:0 language=eng \
                     -metadata:s:s:1 language=jpn \
                     -shortest \
                     $out/dualsubs.mkv

              # 6. MP3 with embedded ID3v2 attached_pic JPEG cover —
              # make_audio_fixture_with_cover. Two ffmpeg passes: one
              # for the 64x64 magenta JPEG, one for the mux.
              ffmpeg -hide_banner -loglevel error -nostdin \
                     -f lavfi -i "color=c=magenta:s=64x64:d=1" \
                     -frames:v 1 -f image2 \
                     $out/cover.jpg
              ffmpeg -hide_banner -loglevel error -nostdin \
                     -f lavfi -i "sine=frequency=440:duration=1" \
                     -i $out/cover.jpg \
                     -map 0:a:0 -map 1:v:0 \
                     -c:a libmp3lame -b:a 64k \
                     -c:v mjpeg \
                     -disposition:v:0 attached_pic \
                     -id3v2_version 3 \
                     -shortest \
                     $out/withcover.mp3
            '';

        # Skeleton rootfs (passwd / group / writable /tmp + state dirs) is
        # written as REAL files into the image layer via `extraCommands`
        # below — NOT a separate store path added to `contents`. A
        # store-path skeleton makes /etc/passwd a symlink into /nix/store,
        # which kind's containerd snapshotter rejects when run under
        # (rootless) podman: "openat etc/passwd: path escapes from parent".
        # Real in-rootfs files load identically under docker + podman + kind.

        # OCI image — distroless layered image. Only defined for linux
        # systems; on darwin nothing useful runs in a container. The
        # `nix build` invocation from darwin targets the linux variant
        # explicitly (via `--system aarch64-linux` or via the
        # `packages.<arch>-linux.oci` attribute path), dispatching to
        # the configured linux-builder.
        #
        # streamLayeredImage (not buildLayeredImage): `.#oci` is a SCRIPT that
        # writes the image tar to stdout on demand, piped straight into skopeo
        # at publish time. Avoids materialising + gzipping the ~150 MB tarball
        # into the nix store (and the artifact round-trip). Same args as
        # buildLayeredImage.
        # Fonts for subtitle burn-in. libass resolves every font name through
        # fontconfig, and the distroless image shipped neither fonts nor a
        # fontconfig cache: each burn logged "No writable cache directories
        # /var/cache/fontconfig /var/lib/pharos/.cache/fontconfig", rescanned
        # from nothing, and flooded stderr — which then filled the tail the
        # worker reports, hiding the actual ffmpeg error behind the noise.
        #
        # DejaVu is libass's own default family; Liberation supplies the
        # metric-compatible Arial/Times/Courier that subtitle scripts name far
        # more often than they ship.
        subtitleFonts = pkgs.symlinkJoin {
          name = "pharos-subtitle-fonts";
          paths = [ pkgs.dejavu_fonts pkgs.liberation_ttf ];
        };
        # A fonts.conf whose <cachedir> is a cache built HERE, so the running
        # container never needs to write one.
        fontsConf = pkgs.runCommand "pharos-fonts-conf"
          { nativeBuildInputs = [ pkgs.fontconfig ]; } ''
            mkdir -p $out/etc/fonts $out/var/cache/fontconfig
            cat > $out/etc/fonts/fonts.conf <<EOF
            <?xml version="1.0"?>
            <!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
            <fontconfig>
              <dir>${subtitleFonts}/share/fonts</dir>
              <cachedir>$out/var/cache/fontconfig</cachedir>
              <!-- Generic-family and metric-alias rules. Without them a
                   script asking for Arial resolves to whatever sorts first
                   rather than to metric-compatible Liberation Sans. -->
              <include ignore_missing="yes">${pkgs.fontconfig.out}/etc/fonts/conf.d</include>
            </fontconfig>
            EOF
            FONTCONFIG_FILE=$out/etc/fonts/fonts.conf fc-cache --force --system-only
          '';

        # Enough to keep each big leaf package in its own layer; every layer is
        # one more blob for skopeo to check on each tag pushed.
        ociDepLayers = 32;
        ociImage = pkgs.dockerTools.streamLayeredImage {
          name = "pharos";
          tag = "latest";
          architecture = if pkgs.stdenv.hostPlatform.isAarch64 then "arm64" else "amd64";
          contents = [
            pharos
            transcodeWorker
            ffmpegGpu
            # 008 — URL-backed sources. Present unconditionally rather than
            # behind a build flag: the feature is off by default at RUNTIME
            # (`[remote].enabled`), so shipping the binary costs an unused
            # dependency while omitting it would make enabling the feature
            # require a rebuild rather than a config change.
            pkgs.yt-dlp
            # VA-API driver (radeonsi_drv_video.so) for libva, which ffmpeg's
            # VAAPI backend dlopens. Without it every VAAPI trial encode fails
            # with "va_openDriver() returns -1".
            pkgs.mesa
            pkgs.cacert
            pkgs.tzdata
            subtitleFonts
            fontsConf
          ];
          # pharos is the only store path that changes per commit. Give it its
          # own layer, stacked last, so a deploy re-pushes and re-unpacks just
          # that layer: containerd keys each unpacked layer by its whole parent
          # chain, so anything stacked above pharos is unpacked again too.
          # The nixpkgs deps only change on a nixpkgs bump, which rewrites most
          # of them anyway, so they share ociDepLayers layers. Reversing around
          # limit_layers merges the small, widely shared libs into one base
          # layer and leaves the big leaf packages (llvm, mesa, deno) their own.
          layeringPipeline = [
            [ "subcomponent_in" [ pharos ] ]
            [ "over" "rest" [ "pipe" [ [ "popularity_contest" ] [ "reverse" ] [ "limit_layers" ociDepLayers ] [ "reverse" ] ] ] ]
            [ "reorder" [ "rest" "main" ] ]
            [ "flatten" ]
          ];
          # Real /etc + state dirs in the rootfs (see note above). chmod 1777
          # /tmp for ffmpeg + tokio getrandom; a passwd/group entry for the
          # non-root pharos user.
          extraCommands = ''
            mkdir -p etc var/lib/pharos/db var/lib/pharos/media var/lib/pharos/cache tmp share
            # ADR-0033: pharos serves its own UI from `[server].ui_dir`.
            # Copied, not linked: the server indexes regular files only.
            cp -r ${pharosUiBundle} share/pharos-ui
            chmod -R u+w share/pharos-ui
            printf 'root:x:0:0::/root:/sbin/nologin\npharos:x:1000:1000::/var/lib/pharos:/sbin/nologin\n' > etc/passwd
            printf 'root:x:0:\npharos:x:1000:\n' > etc/group
            chmod 1777 tmp
          '';
          config = {
            Entrypoint = [ "${pharos}/bin/pharos" ];
            Cmd = [
              "--config"
              "/etc/pharos/config.toml"
              "serve"
            ];
            ExposedPorts = {
              "8096/tcp" = { };
            };
            Env = [
              "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
              "PATH=${pharos}/bin:${transcodeWorker}/bin:${ffmpegGpu}/bin:${pkgs.yt-dlp}/bin"
              # Explicit worker path so the transcode scheduler uses the
              # crash-isolated worker pool, not the inline-ffmpeg fallback.
              "PHAROS_TRANSCODE_WORKER=${transcodeWorker}/bin/transcode-worker"
              # Subtitle burn-in: point libass at the prebuilt font cache
              # (see `fontsConf`) so no burn ever tries to write one.
              "FONTCONFIG_FILE=${fontsConf}/etc/fonts/fonts.conf"
              # libva searches FHS paths that do not exist in this image.
              "LIBVA_DRIVERS_PATH=${pkgs.mesa}/lib/dri"
              # Same for Vulkan: the GPU tonemap route (ADR-0072) loads radv
              # through the loader, which otherwise finds no ICD in this image.
              # Both names, as older loaders read only the first.
              "VK_ICD_FILENAMES=${pkgs.mesa}/share/vulkan/icd.d/radeon_icd.x86_64.json"
              "VK_DRIVER_FILES=${pkgs.mesa}/share/vulkan/icd.d/radeon_icd.x86_64.json"
            ];
            WorkingDir = "/var/lib/pharos";
          };
        };

        # ADR-0066: lyric word times by forced alignment, in an image of its
        # own so torch stays out of `oci`. CI publishes it tagged by store hash.
        alignerModel = pkgs.fetchurl {
          url = "https://dl.fbaipublicfiles.com/mms/torchaudio/ctc_alignment_mling_uroman/model.pt";
          hash = "sha256-IO8Sljq0kkvvSaxPx/WK1dou5DssEbyMhTybkOzbxoA=";
        };
        # torch.hub finds the MMS_FA weights under $TORCH_HOME/hub/checkpoints,
        # so the service never downloads at run time.
        alignerTorchHome = pkgs.linkFarm "pharos-aligner-torch-home" [
          {
            name = "hub/checkpoints/model.pt";
            path = alignerModel;
          }
        ];
        # Spec 039: the MMS_FA weights as one mmappable f32 file plus index,
        # for the Rust aligner. torch runs only here, at build time.
        alignerWeights = pkgs.runCommand "pharos-aligner-weights" {
          nativeBuildInputs = [
            (pkgs.python3.withPackages (ps: [ ps.torch ps.torchaudio ps.numpy ]))
          ];
          TORCH_HOME = alignerTorchHome;
        } ''
          python3 ${./crates/pharos-align/tools/export_weights.py} $out
        '';
        # Spec 042 slice 3 / ADR-0125: htdemucs, the vocal separator, as Burn
        # code and weights. torch exports its network to ONNX here, at build
        # time; burn-onnx's onnx2burn turns that into Rust and a .bpk.
        separatorCheckpoint = pkgs.fetchurl {
          url = "https://dl.fbaipublicfiles.com/demucs/hybrid_transformer/955717e8-8726e21a.th";
          hash = "sha256-hybiGpk5eMe6CG04cudgjX1b/KZGykrKRZ/9qET6qLQ=";
        };
        # Only its model classes are imported (to unpickle the checkpoint),
        # so the wheel goes on PYTHONPATH as is, without its I/O deps.
        demucsSrc = pkgs.runCommand "demucs-4.1.0-src" {
          nativeBuildInputs = [ pkgs.unzip ];
          wheel = pkgs.fetchurl {
            url = "https://files.pythonhosted.org/packages/py3/d/demucs/demucs-4.1.0-py3-none-any.whl";
            hash = "sha256-SRaoBHAgM86TSmzfp+ON3gP3p6boX0HQEg7v6eKWZ1g=";
          };
        } ''
          mkdir -p $out
          unzip -q $wheel 'demucs/*' -d $out
        '';
        separatorOnnx = pkgs.runCommand "pharos-separator-onnx" {
          nativeBuildInputs = [
            (pkgs.python3.withPackages (ps: [
              ps.torch ps.einops ps.julius ps.numpy ps.onnx ps.onnxruntime
            ]))
          ];
          PYTHONPATH = demucsSrc;
        } ''
          python3 ${./crates/pharos-align/tools/export_separator.py} ${separatorCheckpoint} $out
        '';
        onnx2burn = craneLib.buildPackage {
          src = pkgs.fetchCrate {
            pname = "burn-onnx";
            version = "0.22.0";
            hash = "sha256-kiZqIQYO7gnURweiTZepXM15eTgVTFoOlnOitUmN3OQ=";
          };
          cargoExtraArgs = "--bin onnx2burn";
          doCheck = false;
        };
        # htdemucs.rs (included by pharos-align's `separate` feature) and
        # htdemucs.bpk (read at run time).
        separatorModel = pkgs.runCommand "pharos-separator-model" {
          nativeBuildInputs = [
            onnx2burn
            (pkgs.python3.withPackages (ps: [ ps.cbor2 ]))
          ];
          # The generated source names the ONNX file in its first comment,
          # which would carry the 200 MiB ONNX copy into every closure.
          disallowedReferences = [ separatorOnnx ];
        } ''
          onnx2burn ${separatorOnnx}/htdemucs.onnx gen --no-development
          mkdir -p $out
          sed '1s|^// Generated from ONNX .*|// Generated from htdemucs.onnx by burn-onnx|' gen/htdemucs.rs > $out/htdemucs.rs
          python3 -I ${./crates/pharos-align/tools/strip_param_ids.py} gen/htdemucs.bpk $out/htdemucs.bpk
        '';
        # Spec 042 / ADR-0125: the recogniser's weights, whisper.cpp's ggml
        # large-v3-turbo, read at run time; pinned to the repository commit.
        recogniserModel = pkgs.fetchurl {
          url = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3-turbo.bin";
          hash = "sha256-H8cPd0046xaZk6w5Huo1fvR8iHV+9y7llDh5t+jivGk=";
        };
        aligner = pkgs.python3Packages.buildPythonApplication {
          pname = "pharos-aligner";
          version = "0.1.0";
          pyproject = true;
          src = ./aligner;
          build-system = [ pkgs.python3Packages.setuptools ];
          dependencies = [
            pkgs.python3Packages.torch
            pkgs.python3Packages.torchaudio
            # ADR-0105: spans to Tempo over OTLP/gRPC.
            pkgs.python3Packages.opentelemetry-api
            pkgs.python3Packages.opentelemetry-sdk
            pkgs.python3Packages.opentelemetry-exporter-otlp-proto-grpc
          ];
          nativeCheckInputs = [ pkgs.python3Packages.pytestCheckHook ];
          # One list element per word: the nixpkgs update's makeWrapper no
          # longer splits "--prefix PATH : …" written as one string.
          makeWrapperArgs = [
            "--prefix" "PATH" ":" "${pkgs.ffmpeg-headless}/bin"
            "--set-default" "TORCH_HOME" "${alignerTorchHome}"
          ];
        };
        alignerImage = pkgs.dockerTools.streamLayeredImage {
          name = "pharos-aligner";
          tag = "latest";
          architecture = if pkgs.stdenv.hostPlatform.isAarch64 then "arm64" else "amd64";
          contents = [ aligner ];
          extraCommands = ''
            mkdir -p etc tmp
            printf 'root:x:0:0::/root:/sbin/nologin\npharos:x:1000:1000::/tmp:/sbin/nologin\n' > etc/passwd
            printf 'root:x:0:\npharos:x:1000:\n' > etc/group
            chmod 1777 tmp
          '';
          config = {
            Entrypoint = [ "${aligner}/bin/pharos-aligner" ];
            User = "1000:1000";
            ExposedPorts = {
              "8790/tcp" = { };
            };
            Env = [ "PHAROS_ALIGNER_MEDIA_ROOT=/var/lib/pharos/media" ];
            # Links the GHCR package to this repository.
            Labels = {
              "org.opencontainers.image.source" = "https://github.com/alisonjenkins/pharos";
            };
          };
        };

        # Spec 039 / ADR-0116: the Rust aligner, GPU pass included. Its own
        # deps artifact, since Burn and wgpu are behind the `vulkan` feature
        # and the server's artifact never compiles them. Spec 042 adds the
        # recogniser and separator (ADR-0124/0125).
        alignerRsArgs = pharosCommonArgs // {
          pname = "pharos-align";
          cargoExtraArgs = "--package pharos-align --features vulkan,recognise,separate";
          nativeBuildInputs = pharosCommonArgs.nativeBuildInputs ++ recogniseTools;
          buildInputs = pharosCommonArgs.buildInputs ++ recogniseLibs;
          dontUseCmakeConfigure = true;
          PHAROS_SEPARATOR_MODEL = separatorModel;
        };
        alignerRsDeps = craneLib.buildDepsOnly alignerRsArgs;
        alignerRs = craneLib.buildPackage (
          alignerRsArgs
          // {
            cargoArtifacts = alignerRsDeps;
            cargoExtraArgs = "--package pharos-align --features vulkan,recognise,separate --bin pharos-aligner";
            # The crate's suite runs in pharosTests; its GPU tests need a device.
            doCheck = false;
          }
        );
        # radv's manifest is named for the CPU it was built for.
        radvIcd = "${pkgs.mesa}/share/vulkan/icd.d/radeon_icd.${pkgs.stdenv.hostPlatform.parsed.cpu.name}.json";
        alignerRsImage = pkgs.dockerTools.streamLayeredImage {
          # Its own name until the cutover (T039-26), so the Python image's
          # tags and the shadow deployment's never collide.
          name = "pharos-aligner-rs";
          tag = "latest";
          architecture = if pkgs.stdenv.hostPlatform.isAarch64 then "arm64" else "amd64";
          contents = [ alignerRs pkgs.cacert ];
          # The cache directory exists and is writable without a volume; the
          # chart mounts a persistent one over it (R14).
          extraCommands = ''
            mkdir -p etc tmp var/cache/pharos-aligner
            printf 'root:x:0:0::/root:/sbin/nologin\npharos:x:1000:1000::/tmp:/sbin/nologin\n' > etc/passwd
            printf 'root:x:0:\npharos:x:1000:\n' > etc/group
            chmod 1777 tmp var/cache/pharos-aligner
          '';
          config = {
            Entrypoint = [ "${alignerRs}/bin/pharos-aligner" ];
            User = "1000:1000";
            ExposedPorts = {
              "8790/tcp" = { };
            };
            Env = [
              "PHAROS_ALIGNER_MEDIA_ROOT=/var/lib/pharos/media"
              "PHAROS_ALIGNER_WEIGHTS=${alignerWeights}"
              "PHAROS_ALIGNER_FFMPEG=${pkgs.ffmpeg-headless}/bin/ffmpeg"
              "PHAROS_ALIGNER_CACHE_DIR=/var/cache/pharos-aligner"
              # Spec 042: the recogniser's stages; a blank value turns them
              # off. The separator's weights are the ones built in.
              "PHAROS_ALIGNER_RECOGNISER_MODEL=${recogniserModel}"
              # wgpu dlopens libvulkan.so.1, which no FHS path holds here,
              # and the loader then needs radv's manifest. Both names, as
              # older loaders read only the first.
              "LD_LIBRARY_PATH=${pkgs.vulkan-loader}/lib"
              "VK_ICD_FILENAMES=${radvIcd}"
              "VK_DRIVER_FILES=${radvIcd}"
            ];
            Labels = {
              "org.opencontainers.image.source" = "https://github.com/alisonjenkins/pharos";
            };
          };
        };

        # The pharos Dioxus UI compiled to a static WASM bundle via `dx`.
        # Built reproducibly in the nix sandbox: cargo deps are vendored from
        # Cargo.lock (offline), wasm-bindgen-cli is `wasmBindgenCli` above,
        # and binaryen supplies wasm-opt. Output is the `dx` web `public/`
        # dir (index.html + /assets/{wasm,js}); pharos.css is copied in
        # (dx 0.7's legacy [web.resource].style no longer copies it). pharos
        # serves it at /ui/ from the OCI image (ADR-0038).
        uiSrc = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = path: _type:
            let rel = pkgs.lib.removePrefix (toString ./. + "/") (toString path);
            in !(pkgs.lib.hasPrefix "target" rel
                  || pkgs.lib.hasPrefix "result" rel
                  || pkgs.lib.hasPrefix ".git" rel);
        };
        pharosUiBundle = pkgs.stdenv.mkDerivation {
          pname = "pharos-ui-bundle";
          version = "0.0.0";
          src = uiSrc;
          nativeBuildInputs = [
            rustToolchain
            dioxusCli
            # dx 0.8 minifies JS with esbuild and cannot download it here.
            pkgs.esbuild
            wasmBindgenCli
            pkgs.binaryen
            # pharos-api's build script compiles the schema with `capnp`.
            pkgs.capnproto
            # Build scripts and proc macros link for the build machine with
            # .cargo/config.toml's `-fuse-ld=mold` (ADR 0174).
            pkgs.mold
            pkgs.rustPlatform.cargoSetupHook
          ];
          cargoDeps = pkgs.rustPlatform.importCargoLock {
            lockFile = ./Cargo.lock;
          };
          buildPhase = ''
            runHook preBuild
            export HOME=$TMPDIR
            # dx keeps DWARF by default, and binaryen aborts re-emitting it
            # (wasm-opt SIGABRT), which ships the wasm unoptimised.
            # `wasm-release` (Cargo.toml) builds for size: opt-level z, fat LTO, 1 CGU.
            # Name the platform, bin and feature: with pharos-tv and its `mobile`
            # feature beside them, dx can no longer infer the target triple.
            dx build --platform web --package pharos-ui --bin pharos-ui-web --features web --release --profile wasm-release --debug-symbols false
            # The PDF renderer is a second, separate wasm module (quire-pdf,
            # spec 023 slice 5) that the reader loads only when a PDF is
            # opened; it is never linked into the main wasm above.
            cargo build --profile wasm-release --package quire-pdf --lib --target wasm32-unknown-unknown
            wasm-bindgen --target web --no-typescript --out-dir quire-pdf-pkg --out-name quire_pdf \
              target/wasm32-unknown-unknown/wasm-release/quire_pdf.wasm
            # Not --all-features: that enables compact imports and string
            # references, which Chrome refuses to instantiate. These are what
            # rustc's wasm32 target emits.
            wasm-opt -Oz --strip-debug --strip-producers \
              --enable-bulk-memory --enable-bulk-memory-opt --enable-nontrapping-float-to-int \
              --enable-sign-ext --enable-mutable-globals --enable-multivalue --enable-reference-types \
              -o quire-pdf-pkg/quire_pdf_bg.opt.wasm quire-pdf-pkg/quire_pdf_bg.wasm
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            mkdir -p $out
            cp -r target/dx/pharos-ui-web/release/web/public/. $out/
            # dx preloads the JS glue as a classic script, but loads it as a
            # module; Firefox fetches it twice and warns the preload went
            # unused. modulepreload is the matching hint (V895).
            sed -i 's|<link rel="preload" as="script" \(href="[^"]*\.js"\) crossorigin>|<link rel="modulepreload" \1>|g' $out/index.html
            if grep -Eq '<link[^>]*(rel="preload"[^>]*as="script"|as="script"[^>]*rel="preload")' $out/index.html \
              || ! grep -q 'rel="modulepreload"' $out/index.html; then
              echo "pharosUiBundle: index.html preloads a script as a classic script, or has no modulepreload" >&2
              exit 1
            fi
            # dx logs a failed wasm-opt and carries on; DWARF left in the wasm
            # is the sign it never ran (V206).
            for wasm in $out/assets/*.wasm; do
              if grep -q --binary-files=binary '\.debug_info' "$wasm"; then
                echo "pharosUiBundle: $wasm still has DWARF; wasm-opt did not run" >&2
                exit 1
              fi
            done
            install -Dm644 crates/pharos-ui/assets/pharos.css $out/assets/pharos.css
            # The service worker template (ADR-0110); pharos-server fills in the
            # bundle hash and the shell's URLs when it loads the bundle.
            install -Dm644 crates/pharos-ui/assets/sw.js $out/sw.js
            # Logos, favicons and the web manifest (crates/pharos-ui/assets/brand).
            mkdir -p $out/assets/brand
            cp crates/pharos-ui/assets/brand/*.{svg,png,ico,webmanifest} $out/assets/brand/
            # JASSUB, vendored and pinned (ADR-0057); the watch page loads it
            # only to draw an ASS/SSA subtitle.
            for f in crates/pharos-ui/assets/vendor/jassub/*; do
              install -Dm644 "$f" "$out/assets/vendor/jassub/$(basename "$f")"
            done
            # quire-pdf's wasm-bindgen module and the loader script that
            # starts it (ADR-0047); fetched only when a PDF is opened.
            install -Dm644 crates/pharos-ui/assets/pdf/loader.js $out/assets/pdf/loader.js
            install -Dm644 quire-pdf-pkg/quire_pdf.js $out/assets/pdf/quire_pdf.js
            install -Dm644 quire-pdf-pkg/quire_pdf_bg.opt.wasm $out/assets/pdf/quire_pdf_bg.wasm
            # Licences of the crates and the fonts and CMaps built into the module.
            install -Dm644 crates/pharos-ui/assets/pdf/NOTICE.txt $out/assets/pdf/NOTICE.txt
            # Subtitle fonts (SIL OFL), each with its licence: Liberation Sans,
            # which pharos-subs draws plain text in (spec 026), and the pack
            # the ASS renderer gets for styled tracks (V530). Each is fetched
            # only when a subtitle uses it.
            for f in crates/pharos-ui/assets/fonts/{*.ttf,LICENSE-*}; do
              install -Dm644 "$f" "$out/assets/fonts/$(basename "$f")"
            done
            runHook postInstall
          '';
          dontFixup = true;
        };

        # Both UIs are the same shape: an **angie** (nginx fork) pod that
        # serves a static SPA bundle under a URL prefix and reverse-proxies
        # every other request (the REST API + websocket) to pharos
        # (`$PHAROS_URL`, default the in-cluster service). So the browser
        # sees ONE same-origin server — the boot `/System/Info/Public` probe
        # and all traffic resolve through angie — mirroring the compat
        # suite's `http-server --proxy PHAROS?` fixture (cross-origin fails:
        # the connect probe must be same-origin). `__PHAROS_URL__` is the
        # only runtime knob; the entrypoint seds it into the config.
        # B278: angie's default access log writes the whole request line,
        # and jellyfin-web puts the session token in media URLs as
        # `api_key=`, so live tokens reached Loki. Log the path only: no
        # query string and no Referer.
        angieAccessLog = ''
          log_format pharos_noquery '$remote_addr - [$time_local] "$request_method $uri $server_protocol" $status $body_bytes_sent $request_time "$http_user_agent"';
          access_log /dev/stdout pharos_noquery;
        '';
        mkAngieUi = { pname, port, prefix, bundle }:
          let
            conf = pkgs.writeText "${pname}.angie.conf" ''
              daemon off;
              worker_processes 1;
              pid /tmp/angie/angie.pid;
              error_log /dev/stderr warn;
              events { worker_connections 1024; }
              http {
                include ${pkgs.angie}/conf/mime.types;
                # The stock table has no entry for the UI's web manifest.
                types { application/manifest+json webmanifest; font/ttf ttf; }
                default_type application/octet-stream;
                ${angieAccessLog}
                sendfile on;

                # B162 — compress text on the way out. The jellyfin-web bundle
                # ships a 1 MB stylesheet and comparable JS, and pharos's list
                # endpoints answer with large JSON; none of it was compressed,
                # so every page load moved several MB in full over the WAN.
                #
                # Deliberately done HERE and not as actix `Compress`
                # middleware: angie already fronts every pharos response, and
                # an actix compressor would also sit on the video/segment/image
                # paths, where switching a response to chunked transfer breaks
                # the Content-Length and Range handling those paths depend on
                # (B101 was a size-0 DirectPlay HEAD; B140 a range served
                # whole). Compressing at the proxy keeps that risk off the
                # media paths entirely.
                #
                # `gzip_types` is an ALLOW-list of text-shaped types for the
                # same reason: video, images and `application/octet-stream` are
                # already compressed or must not be touched — the bandwidth
                # probe (B161) is octet-stream and would be meaningless if
                # squeezed. text/html is always included by angie implicitly.
                gzip on;
                gzip_vary on;
                gzip_proxied any;
                gzip_comp_level 5;
                gzip_min_length 1024;
                gzip_types
                  text/plain
                  text/css
                  text/javascript
                  text/xml
                  application/javascript
                  application/json
                  application/manifest+json
                  application/xml
                  image/svg+xml
                  # The UI's wasm (the largest asset of the bundle, about a
                  # third of its size gzipped) and its subtitle fallback font.
                  application/wasm
                  font/ttf;
                client_body_temp_path /tmp/angie/client_body;
                proxy_temp_path        /tmp/angie/proxy;
                fastcgi_temp_path      /tmp/angie/fastcgi;
                uwsgi_temp_path        /tmp/angie/uwsgi;
                scgi_temp_path         /tmp/angie/scgi;

                # websocket upgrade plumbing (jellyfin /socket, dioxus ws).
                map $http_upgrade $connection_upgrade {
                  default upgrade;
                  ""      close;
                }

                # B165 — keep the CLIENT's scheme, don't substitute our own.
                # TLS terminates at the cluster gateway, which forwards plain
                # HTTP here and states the original scheme in
                # X-Forwarded-Proto. Setting that header to `$scheme`
                # overwrote `https` with this listener's own `http`, so every
                # absolute URL pharos derives from it came back plaintext —
                # `/System/Info/Public` advertised
                # `LocalAddress: http://<public host>` on an HTTPS-only
                # deployment. Honour an inbound value; fall back to $scheme
                # only when there is nothing in front of us.
                map $http_x_forwarded_proto $forwarded_proto {
                  default $http_x_forwarded_proto;
                  ""      $scheme;
                }

                server {
                  listen ${toString port};

                  # Keep internally-generated redirects (the /→/prefix/ ones
                  # below) RELATIVE. With the default `absolute_redirect on`,
                  # angie rebuilds the Location as `$scheme://$host:$port/...`
                  # using this listen port (8097) + the backend's http scheme —
                  # so behind the HTTPS gateway `/` 302'd to
                  # `http://host:8097/web/`, leaking the internal port + wrong
                  # scheme. Off → `Location: /${prefix}/`, resolved by the
                  # browser against the real external URL.
                  absolute_redirect off;

                  # A handful of SERVER APIs live under the web prefix
                  # (jellyfin serves /web/ConfigurationPages from the server,
                  # not the static bundle). This regex beats the /${prefix}/
                  # static prefix-match below, so proxy them to pharos —
                  # otherwise the SPA-index fallback returns HTML and
                  # jellyfin-web's dashboard crashes ("r.map is not a
                  # function", mapping HTML instead of the JSON array).
                  location ~* ^/${prefix}/configurationpages?(/|$) {
                    proxy_pass __PHAROS_URL__;
                    proxy_http_version 1.1;
                    proxy_set_header Host              $host;
                    proxy_set_header X-Real-IP         $remote_addr;
                    proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
                    proxy_set_header X-Forwarded-Proto $forwarded_proto;
                  }

                  # SPA served under /${prefix}/; its files live at the
                  # bundle dir root, aliased in. try_files falls back to the
                  # SPA index for client-side routes.
                  location = /         { return 302 /${prefix}/; }
                  location = /${prefix} { return 302 /${prefix}/; }
                  location /${prefix}/ {
                    alias ${bundle}/;
                    try_files $uri $uri/ /${prefix}/index.html;
                  }

                  # Everything else → pharos (same-origin REST + websocket).
                  location / {
                    proxy_pass __PHAROS_URL__;
                    proxy_http_version 1.1;
                    proxy_set_header Host              $host;
                    proxy_set_header X-Real-IP         $remote_addr;
                    proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
                    proxy_set_header X-Forwarded-Proto $forwarded_proto;
                    proxy_set_header Upgrade           $http_upgrade;
                    proxy_set_header Connection        $connection_upgrade;
                  }
                }
              }
            '';
            entrypoint = pkgs.writeShellApplication {
              name = "${pname}-entrypoint";
              runtimeInputs = [ pkgs.coreutils pkgs.gnused pkgs.angie ];
              text = ''
                : "''${PHAROS_URL:=http://pharos:8096}"
                mkdir -p /tmp/angie
                sed "s|__PHAROS_URL__|''${PHAROS_URL}|g" \
                  ${conf} > /tmp/angie/angie.conf
                # -e overrides the compiled-in default error-log path
                # (/var/log/angie) which the non-root image cannot create.
                exec angie -e /dev/stderr -c /tmp/angie/angie.conf
              '';
            };
          in
          # streamLayeredImage: a stdout-streaming script (see the pharos
          # ociImage note) — piped into skopeo at publish, no store tarball.
          pkgs.dockerTools.streamLayeredImage {
            name = pname;
            tag = "latest";
            architecture = if pkgs.stdenv.hostPlatform.isAarch64 then "arm64" else "amd64";
            contents = [ entrypoint pkgs.cacert ];
            # angie writes its pid + temp dirs under /tmp (writable /tmp);
            # and when the master runs as root it drops workers to `nobody`,
            # so /etc/passwd must carry that entry (+ a pharos:1000 user for
            # the k8s non-root securityContext).
            extraCommands = ''
              mkdir -p etc tmp
              printf 'root:x:0:0::/root:/sbin/nologin\nnobody:x:65534:65534::/:/sbin/nologin\npharos:x:1000:1000::/var/lib/pharos:/sbin/nologin\n' > etc/passwd
              printf 'root:x:0:\nnogroup:x:65534:\npharos:x:1000:\n' > etc/group
              chmod 1777 tmp
            '';
            config = {
              Entrypoint = [ "${entrypoint}/bin/${pname}-entrypoint" ];
              Env = [ "PHAROS_URL=http://pharos:8096" ];
              ExposedPorts = { "${toString port}/tcp" = { }; };
            };
          };

        # B175 — jellyfin-web's book reader, with the 100 ms-per-chapter
        # sleep taken out of it.
        #
        # `bookPlayer` renders the book, hides it behind `opacity: 0`, and
        # keeps the spinner up until `book.locations.generate(1024)` resolves.
        # epub.js 0.3.93 (the version jellyfin-web 10.11.8 pins, and still the
        # newest release) ends `Locations.process` with
        #
        #     this.processingTimeout = setTimeout(() => completed.resolve(…), this.pause)
        #
        # and `this.pause = pause || 100`, which nothing in jellyfin-web
        # overrides. So opening a book costs a flat **100 ms per linear spine
        # section of pure idle wait**, measured at 101.1 ms/section across six
        # real library books and invariant to file size and to
        # `--disable-background-timer-throttling`. Deployed, that is 1.3 s for
        # a 12-section book and 34.6 s for a 342-section one, on top of a
        # ~100 ms render and an 8–380 ms download. Nothing server-side can
        # reach it; V124.
        #
        # Rewriting the constant to 0 keeps the `setTimeout` — so each section
        # still yields to the event loop and the tab stays responsive — while
        # deleting the sleep.
        #
        # The rewrite MUST fail the build rather than miss: the identifier is
        # minifier-chosen, so a nixpkgs bump can rename it, and a patch that
        # silently no-ops would leave the slowness in place while every test
        # here still passed. Hence the exact-one-match assertions and the
        # post-conditions below.
        threeJs = pkgs.fetchurl {
          url = "https://cdn.jsdelivr.net/npm/three@0.160.1/build/three.min.js";
          sha256 = "1yj93pp5g5wg46j9g16lgizxwdg1mwpv9x3h65mwj5rjyj4nf30p";
        };

        jellyfinWebBundle =
          pkgs.runCommand "jellyfin-web-${pkgs.jellyfin-web.version}-epubjs-unpaused"
            { nativeBuildInputs = [ pkgs.gnugrep pkgs.gnused ]; }
            ''
              cp -r --no-preserve=mode,ownership \
                ${pkgs.jellyfin-web}/share/jellyfin-web "$out"

              pat='this\.pause=[A-Za-z_$][A-Za-z0-9_$]*\|\|100'

              hits=$(grep -rlE "$pat" "$out" || true)
              n=$(printf '%s' "$hits" | grep -c . || true)
              if [ "$n" -ne 1 ]; then
                echo "epub.js pause patch matched $n files, expected exactly 1." >&2
                echo "jellyfin-web ${pkgs.jellyfin-web.version} minified it differently;" >&2
                echo "re-derive the pattern from Locations.process before bumping." >&2
                exit 1
              fi

              occ=$(grep -oE "$pat" "$hits" | grep -c . || true)
              if [ "$occ" -ne 1 ]; then
                echo "epub.js pause patch matched $occ sites in $hits, expected 1." >&2
                exit 1
              fi

              # The identifier is captured and re-emitted rather than kept via
              # `\1` + `0`, because `\10` is an ambiguous backreference.
              sed -i -E \
                "s/this\.pause=([A-Za-z_$][A-Za-z0-9_$]*)\|\|100/this.pause=\1||0/" \
                "$hits"

              # Post-conditions, both directions: the old constant is gone AND
              # the new one is present. Asserting only the first would pass on
              # a sed that deleted the assignment outright.
              if grep -qE "$pat" "$hits"; then
                echo "epub.js pause patch left the 100 ms constant behind." >&2
                exit 1
              fi
              if ! grep -qE 'this\.pause=[A-Za-z_$][A-Za-z0-9_$]*\|\|0[^0-9]' "$hits"; then
                echo "epub.js pause patch did not produce a zero pause." >&2
                exit 1
              fi

              # VR playback (web-patches/jellyfin-vr). Upstream is installed
              # through the JavaScript Injector server plugin, which pharos
              # has no equivalent of, so ship it in the bundle instead.
              # three.js is vendored so the headset needs no third-party CDN.
              mkdir -p "$out/vr"
              cp ${./web-patches/jellyfin-vr/jellyfin-vr.js} "$out/vr/jellyfin-vr.js"
              cp ${threeJs} "$out/vr/three.min.js"
              for f in jellyfin-vr.js three.min.js; do
                if [ ! -s "$out/vr/$f" ]; then
                  echo "jellyfin-vr: $out/vr/$f is missing or empty." >&2
                  exit 1
                fi
              done
              chmod u+w "$out/vr/jellyfin-vr.js"

              # Both rewrites must match exactly once or fail the build: a
              # silent miss leaves a CDN dependency / no VR button behind.
              n=$(grep -c "const THREE_URL = 'https://cdn.jsdelivr.net/" "$out/vr/jellyfin-vr.js" || true)
              if [ "$n" -ne 1 ]; then
                echo "jellyfin-vr THREE_URL line matched $n times, expected 1." >&2
                exit 1
              fi
              # Relative to the page, like every other bundle file, so it
              # resolves under /web/ and under a root-served bundle (the
              # compat harness). Resolved to an absolute URL because
              # loadScript() de-dupes by comparing against script.src.
              sed -i "s|const THREE_URL = '[^']*'|const THREE_URL = new URL('vr/three.min.js', document.baseURI).href|" \
                "$out/vr/jellyfin-vr.js"
              if ! grep -qF "const THREE_URL = new URL('vr/three.min.js', document.baseURI).href" "$out/vr/jellyfin-vr.js"; then
                echo "jellyfin-vr THREE_URL rewrite did not apply." >&2
                exit 1
              fi

              n=$(grep -c '</body>' "$out/index.html" || true)
              if [ "$n" -ne 1 ]; then
                echo "index.html has $n </body> tags, expected 1; jellyfin-web ${pkgs.jellyfin-web.version} changed shape." >&2
                exit 1
              fi
              sed -i 's|</body>|<script src="vr/jellyfin-vr.js" defer></script></body>|' "$out/index.html"
              if ! grep -qF '<script src="vr/jellyfin-vr.js" defer></script></body>' "$out/index.html"; then
                echo "jellyfin-vr script tag was not injected into index.html." >&2
                exit 1
              fi
            '';

        jellyfinWebImage = mkAngieUi {
          pname = "pharos-jellyfin-web";
          port = 8097;
          prefix = "web";
          bundle = jellyfinWebBundle;
        };
        pharosUiImage = mkAngieUi {
          pname = "pharos-ui";
          port = 8098;
          prefix = "ui";
          bundle = pharosUiBundle;
        };

        # docker-compose manifest. Built as a nix store artefact so
        # the same flake commit pins both images + the orchestration
        # config. `dev-stack.sh` materialises this into state dir +
        # invokes `docker compose up`.
        composeFile = pkgs.writeText "pharos-dev-stack.yaml" ''
          services:
            pharos:
              image: pharos:latest
              container_name: pharos-dev-stack
              restart: unless-stopped
              ports:
                - "127.0.0.1:8096:8096"
              volumes:
                - pharos_db:/var/lib/pharos/db
                - pharos_media:/var/lib/pharos/media
                - pharos_cache:/var/lib/pharos/cache
                - ''${PHAROS_CONFIG_HOST}:/etc/pharos/config.toml:ro
            jellyfin-web:
              image: pharos-jellyfin-web:latest
              container_name: pharos-jellyfin-web
              restart: unless-stopped
              # nginx serves the bundle + proxies the REST API to pharos
              # over the compose network, so the browser is same-origin.
              environment:
                - PHAROS_URL=http://pharos:8096
              ports:
                - "127.0.0.1:8097:8097"

          volumes:
            pharos_db:
            pharos_media:
            pharos_cache:
        '';
      in
      {
        packages = {
          default = pharos;
          pharos = pharos;
          pharosTestBins = pharosTestBins;
          integrationFixtures = pharosIntegrationFixtures;
          # Both compiled-deps artifacts behind one output, for CI to pin as a
          # GC root: the build node's auto-GC otherwise deletes them within
          # the hour, and every job then recompiles all of crates.io (~2 min).
          ciWarmRoots = pkgs.linkFarm "pharos-ci-warm-roots" [
            { name = "deps"; path = pharosDeps; }
            { name = "ci-deps"; path = pharosCiDeps; }
          ];
        } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # `oci` + `jellyfinWebOci` + compose only meaningful on
          # linux. On darwin the same attrs resolve under
          # packages.<arch>-linux.* and the linux-builder picks up.
          oci = ociImage;
          jellyfinWebOci = jellyfinWebImage;
          pharosUiOci = pharosUiImage;
          inherit aligner alignerWeights separatorOnnx separatorModel recogniserModel;
          alignerOci = alignerImage;
          inherit alignerRs;
          alignerRsOci = alignerRsImage;
          pharosUiBundle = pharosUiBundle;
          testMediaOci = testMediaImage;
          testMediaTree = pharosTestMedia;
          composeFile = composeFile;
          # Cobalt with the Pharos app built in, for the Kobo reader (ADR-0136).
          kobo = pkgs.callPackage ./kobo { };
        };

        apps.default = {
          type = "app";
          program = "${pharos}/bin/pharos";
        };

        # `nix run .#android-apk [-- --release]` builds the Android TV APK
        # through `nix develop .#android`, then zipaligns and signs it with a
        # keystore from PHAROS_ANDROID_* env vars. The keystore never enters
        # the repo or the store. See specs/025-android-tv/spec.md.
        apps.android-apk = {
          type = "app";
          program =
            let
              script = pkgs.writeShellApplication {
                name = "pharos-android-apk";
                runtimeInputs = [
                  pkgs.coreutils
                  pkgs.findutils
                  pkgs.git
                  pkgs.gnugrep
                  pkgs.gnused
                  pkgs.nix
                ];
                text = builtins.readFile ./scripts/android-apk.sh;
              };
            in
            "${script}/bin/pharos-android-apk";
        };

        # `nix run .#android-phone-apk [-- --release]` builds the Pharos
        # phone APK (spec 044): the shared UI and the car's media service in
        # one libmain.so, signed like the TV APK. See
        # specs/044-android-auto/spec.md.
        apps.android-phone-apk = {
          type = "app";
          program =
            let
              script = pkgs.writeShellApplication {
                name = "pharos-android-phone-apk";
                runtimeInputs = [
                  pkgs.coreutils
                  pkgs.findutils
                  pkgs.git
                  pkgs.gnugrep
                  pkgs.gnused
                  pkgs.nix
                  pkgs.unzip
                  pkgs.zip
                ];
                text = builtins.readFile ./scripts/android-phone-apk.sh;
              };
            in
            "${script}/bin/pharos-android-phone-apk";
        };

        # `nix run .#dev-stack` boots pharos + jellyfin-web as
        # distroless OCI containers built reproducibly via nix
        # dockerTools. On darwin the pharos image build dispatches to
        # the configured linux-builder so the binary inside is a real
        # linux ELF; jellyfin-web bundle bind-mounted from pinned
        # nixpkgs. See scripts/dev-stack.sh for the full pipeline.
        apps.dev-stack = {
          type = "app";
          program =
            let
              script = pkgs.writeShellApplication {
                name = "pharos-dev-stack";
                runtimeInputs = [ pkgs.bash pkgs.coreutils pkgs.nix ];
                text = builtins.readFile ./scripts/dev-stack.sh;
              };
            in
            "${script}/bin/pharos-dev-stack";
        };

        devShells.default = pkgs.mkShell {
          packages = [
            rustToolchain
            # ld.mold for the `-fuse-ld=mold` link flag in .cargo/config.toml —
            # faster native-target links across every cargo build (test job +
            # local dev + compat-playwright). wasm links stay on wasm-ld.
            # ADR 0174.
            pkgs.mold
            pkgs.cargo-nextest
            pkgs.cargo-watch
            pkgs.cargo-deny
            # P52 — workspace dependency-graph + selective test tooling.
            # cargo-guppy enumerates packages affected by a git range
            # (consumed by `just test-changed`); cargo-hakari manages
            # the workspace-hack crate that dedupes feature unification
            # so cargo only compiles a dep once per feature-set
            # (1.7× cumulative speedup on workspace builds).
            pkgs.cargo-guppy
            pkgs.cargo-hakari
            pkgs.cargo-audit
            dioxusCli
            pkgs.esbuild
            wasmBindgenCli
            # 017 — Cap'n Proto compiler for pharos-api's capnpc build step.
            pkgs.capnproto
            # The spawned `ffmpeg` with libplacebo, listed first so it wins
            # on PATH (its bin output only: its dev output would put ffmpeg 8's
            # pkg-config files ahead of 9's) ...
            (pkgs.lib.getBin ffmpegGpu)
            # ... and the libav dev libs ffmpeg-the-third builds against (9.x).
            pkgs.ffmpeg-headless
            # 019 — spumux builds the dvd_subtitle test source.
            pkgs.dvdauthor
            # 008 — resolves a URL-backed source's real locator. In the shell so
            # the resolver's tests and a manual `just`-driven check use the same
            # binary the image ships, rather than whatever the host happens to
            # have on PATH.
            pkgs.yt-dlp
            pkgs.pkg-config
            # spec 044: javac + java for crates/pharos-classgen/jvm-check/run.sh,
            # which CI runs in this shell to load the car's generated classes
            # on a desktop JVM.
            pkgs.jdk17_headless
            # spec 039: pharos-align links OpenBLAS for its CPU forward pass.
            pkgs.openblas
            # spec 042: whisper.cpp for pharos-align's `recognise` feature.
          ] ++ recogniseTools ++ recogniseLibs ++ [
            pkgs.git
            pkgs.just
            pkgs.curl
            # prek — fast Rust reimplementation of pre-commit. Runs the hooks
            # in `.pre-commit-config.yaml` (rustfmt gate) so unformatted code
            # can't be committed. Install once per clone with `prek install`.
            pkgs.prek
            # k8s deploy + Tilt inner-loop (charts/pharos + Tiltfile).
            # `just tilt-up` uses ctlptl to stand up a kind cluster + a local
            # OCI registry (wired together); nix builds the images, Tilt
            # pushes them to the registry, the kind node pulls from it, and
            # the Helm chart deploys. helm renders/lint; kubectl for ops.
            pkgs.kubernetes-helm
            # `just helm-test` reads rendered manifests with yq and runs the
            # selfHeal reaper's jq against a fake kubectl.
            pkgs.yq-go
            pkgs.jq
            pkgs.kind
            pkgs.kubectl
            pkgs.tilt
            pkgs.ctlptl
            pkgs.docker-client
            # skopeo pushes the nix-built OCI archives (`.#oci`,
            # `.#jellyfinWebOci`) straight to GHCR from CI — no docker
            # daemon / load step. `skopeo copy docker-archive:result
            # docker://ghcr.io/...`. Also handy for local publish.
            pkgs.skopeo
            # `dx build --release` runs wasm-opt (binaryen) over the wasm.
            pkgs.binaryen
            # Node + Playwright drive T29 phase 3. jellyfin-web is the
            # upstream prebuilt static bundle, referenced via
            # JELLYFIN_WEB_DIR at runtime. Browser binaries come from the
            # nix-pinned `playwright-driver.browsers` (exported as
            # PLAYWRIGHT_BROWSERS_PATH below) so the suite runs offline and
            # identically on every machine — no `npx playwright install`.
            # The npm `@playwright/test` version (compat-playwright/
            # package.json) is pinned to match `playwright-driver.version`
            # exactly, so the browser revision the npm package expects is
            # the one present in the store path.
            pkgs.nodejs_22
            pkgs.jellyfin-web
            # h264-capable Chromium for the SyncPlay h264 codec smoke
            # (compat-playwright/syncplay-h264-codec.spec.ts). The nix-pinned
            # playwright-driver chromium is a FOSS build with NO h264 decode,
            # so it can only exercise the VP9 path; pkgs.chromium decodes h264
            # and stands in for the Firefox/Zen demuxed-CMAF path in prod.
            pkgs.chromium
            # schemathesis (Layer A of T29) — install separately via:
            #   pipx install schemathesis
            # Not pinned in the flake because nixpkgs lacks a stable
            # top-level attr today. Layer B (`tests/client_compat.rs`)
            # is the hard CI gate; Layer A is best-effort, manual.
          ];
          # ffmpeg-the-third's *-sys crate runs bindgen over the libav
          # headers (only when building `--features backend-lib`); bindgen
          # needs libclang + the libc / clang-builtin include paths (nix
          # doesn't put them on the default search path). ffmpeg-headless
          # (8.1) already exposes the dev libs via pkg-config, and
          # ffmpeg-the-third v5 supports ffmpeg 8.1 — so the FFI build
          # links the same ffmpeg the runtime uses (no version pin needed).
          LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
          BINDGEN_EXTRA_CLANG_ARGS =
            "-isystem ${pkgs.llvmPackages.libclang.lib}/lib/clang/${
              pkgs.lib.versions.major pkgs.llvmPackages.libclang.version
            }/include "
            + "-isystem ${pkgs.glibc.dev}/include";
          shellHook = ''
            echo "pharos devShell — rust $(rustc --version)"
            # Host LD_LIBRARY_PATH overrides ELF RUNPATH and links incompatible host glibc.
            unset LD_LIBRARY_PATH
            # The SAME bundle the image ships (B175 epub.js patch included),
            # so the compat suite exercises what production serves rather than
            # stock upstream.
            export JELLYFIN_WEB_DIR=${jellyfinWebBundle}
            # Pin Playwright's browsers to the nix store path so the compat
            # suite needs no `npx playwright install` and behaves the same
            # on every machine. The version matches package.json's
            # @playwright/test, so chromium-<rev> is present here.
            # The separator's converted network and weights (`--features separate`).
            export PHAROS_SEPARATOR_MODEL=${separatorModel}
            export PLAYWRIGHT_BROWSERS_PATH=${pkgs.playwright-driver.browsers}
            # nix-store browsers are prebuilt + immutable; skip Playwright's
            # apt-style host-dependency probe (false-negatives on non-Debian
            # distros) and any implicit download attempt.
            export PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS=true
            export PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1
            # Absolute path of the h264-capable chromium (see packages list).
            # syncplay-h264-codec.spec.ts launches it via Playwright
            # executablePath; the spec asserts h264 decode and fails loudly
            # with a swap-to-google-chrome hint if this build lacks it.
            export PHAROS_H264_BROWSER=${pkgs.chromium}/bin/chromium
            # Playwright's Firefox decodes AAC and H.264 through the host's
            # libavcodec, which NixOS does not put on the loader path: without
            # it Firefox answers "no" to MP4 audio a second after it starts,
            # and an HLS stream fails in hls.js (manifestIncompatibleCodecs).
            # Its build loads libavcodec 54-61, so ffmpeg 7, not the 9 the
            # server uses. tests/lib/together.ts puts this on Firefox's
            # LD_LIBRARY_PATH.
            export PHAROS_FIREFOX_LIBAV=${pkgs.ffmpeg_7-headless.lib}/lib
            # Firefox opens its sound output through libpulse, which is not on
            # NixOS's loader path either, and a CI pod or headless box has no
            # sound server: every AudioContext then stays "suspended" (B1140).
            # tests/lib/audio-sink.ts puts the library on Firefox's path and,
            # as a Playwright globalSetup, runs this daemon with a null sink.
            export PHAROS_FIREFOX_PULSE=${pkgs.libpulseaudio}/lib
            export PHAROS_PULSEAUDIO=${pkgs.pulseaudio}/bin/pulseaudio
            # Test fixtures for `cargo nextest run -- --ignored
            # ffmpeg_integration`. Built once in /nix/store, cached
            # across CI + dev. Tests skip when env unset.
            export PHAROS_TEST_FIXTURES=${pharosIntegrationFixtures}
          '';
        };

        # 025: `dx build --platform android` for the TV app. Deliberately NOT
        # under `devShells`: `nix flake check` builds every devShell, and this
        # one pulls the unfree Android SDK/NDK. `nix develop .#android` still
        # resolves it from here.
        legacyPackages.android =
          let
            # Its own nixpkgs import: the Android SDK is unfree and needs its
            # licence accepted, which the main `pkgs` does not allow.
            apkgs = import nixpkgs {
              inherit system;
              overlays = [ (import rust-overlay) ];
              config = {
                allowUnfree = true;
                android_sdk.accept_license = true;
              };
            };
            # compileSdk/targetSdk come from each app's Dioxus.toml `[android]`
            # (dx 0.8 defaults both to 34): the phone app builds against 36,
            # the TV app against 34.
            sdk = apkgs.androidenv.composeAndroidPackages {
              platformVersions = [ "34" "36" ];
              buildToolsVersions = [ "34.0.0" "35.0.0" ];
              includeNDK = true;
              includeEmulator = false;
              includeSystemImages = false;
            };
            androidToolchain = rustToolchain.override {
              targets = [
                "armv7-linux-androideabi"
                "aarch64-linux-android"
              ];
            };
            androidHome = "${sdk.androidsdk}/libexec/android-sdk";
          in
          apkgs.mkShell {
            packages = [
              androidToolchain
              dioxusCli
              pkgs.esbuild
              pkgs.capnproto
              pkgs.pkg-config
              # Build scripts and proc macros link for this machine with
              # .cargo/config.toml's `-fuse-ld=mold` (ADR 0174).
              pkgs.mold
              apkgs.jdk17
              sdk.platform-tools
            ];
            shellHook = ''
              unset LD_LIBRARY_PATH
              export ANDROID_HOME=${androidHome}
              export ANDROID_SDK_ROOT=${androidHome}
              export ANDROID_NDK_HOME=$(ls -d ${androidHome}/ndk/* | head -1)
              export JAVA_HOME=${apkgs.jdk17.home}
              # Plain `cargo clippy/check --target <android>` (dx sets these
              # itself) needs the NDK's clang for ring's C and the linker. The
              # prebuilt dir is per host (linux-x86_64, darwin-x86_64), so find it.
              ndk_bin=$(ls -d "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin | head -1)
              export CC_armv7_linux_androideabi=$ndk_bin/armv7a-linux-androideabi24-clang
              export AR_armv7_linux_androideabi=$ndk_bin/llvm-ar
              export CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER=$CC_armv7_linux_androideabi
              export CC_aarch64_linux_android=$ndk_bin/aarch64-linux-android24-clang
              export AR_aarch64_linux_android=$ndk_bin/llvm-ar
              export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$CC_aarch64_linux_android
              # AGP's own aapt2 from maven is a generic-linux binary; use the SDK's.
              export GRADLE_OPTS="-Dorg.gradle.project.android.aapt2FromMavenOverride=${androidHome}/build-tools/35.0.0/aapt2"
            '';
          };

        # `nix flake check` gates the shipped artifact on the whole suite +
        # lints + doctests + a release build — same source + toolchain as
        # `.#pharos`. These are independent derivations sharing only the
        # compiled-deps artifact, so nix runs them in PARALLEL.
        checks.workspace-build = pharos;
        checks.tests = pharosTests;
        checks.doctests = pharosDoctests;
        checks.clippy = pharosClippy;
        checks.clippy-postgres = pharosClippyPostgres;
        checks.clippy-recognise = alignerRecogniseClippy;
        checks.clippy-separate = alignerSeparateClippy;
        checks.fmt = pharosFmt;
        # B278: the angie access log must not carry query strings (tokens).
        checks.angie-access-log = pkgs.runCommand "angie-access-log-check" { } ''
          conf=${pkgs.writeText "angie-access-log.conf" angieAccessLog}
          for leak in '$request ' '$request"' '$request_uri' '$args' '$query_string' '$http_referer' '$arg_'; do
            if grep -qF -- "$leak" "$conf"; then
              echo "angie access log logs $leak, which can carry api_key (B278)" >&2
              exit 1
            fi
          done
          grep -q 'access_log /dev/stdout pharos_noquery;' "$conf"
          touch $out
        '';
        # Runs the store conformance suite against a real ephemeral Postgres.
        checks.postgres = pharosPgTests;

        formatter = pkgs.nixfmt-rfc-style;
      }
    );
}
